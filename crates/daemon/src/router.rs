//! HTTP front end: Host → site → static file or FastCGI to a php-cgi worker.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use phpev_core::config::Config;
use phpev_core::layout::Layout;
use phpev_core::shim;
use phpev_core::sites::{self, Site};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::fastcgi::{self, Event, Params};
use crate::htaccess::{self, Outcome};
use crate::http_util::{empty, escape, full, internal, text, Body, ChannelBody};
use crate::log::{log_info, log_warn};
use crate::metrics::{self, Metrics, Record};
use crate::pool::{Lease, Pools};

/// Response marker (never sent): the request ran PHP, for metrics.
#[derive(Clone, Copy)]
struct ServedByPhp;

/// Files up to this size are read in one go; larger ones are streamed.
const INLINE_FILE_MAX: u64 = 1 << 20;
const STREAM_CHUNK: usize = 64 * 1024;
/// PHP output up to this size is sent with Content-Length in one piece…
const INLINE_RESPONSE_MAX: usize = 1 << 20;
/// …unless PHP pauses longer than this between records (SSE, StreamedResponse,
/// flush() loops): then the rest is streamed as it arrives.
const STREAM_AFTER_PAUSE: Duration = Duration::from_millis(20);
/// A cancelled request whose PHP sends output without ending within this time
/// streams to nobody (SSE, flush() loops): its connection is dropped and PHP
/// stops at its next write, as under Apache.
const DRAIN_OUTPUT_GRACE: Duration = Duration::from_secs(2);

pub struct Router {
    layout: Layout,
    pools: Arc<Pools>,
    metrics: Arc<Metrics>,
    cache: Mutex<SiteCache>,
    /// Site folder → (installed PHP version, when resolved). Resolving reads
    /// `.php-version` files and `bin\php`; doing it per request would put
    /// several blocking file-system calls on the hot path.
    versions: Mutex<HashMap<PathBuf, (String, Instant)>>,
    htaccess: htaccess::Cache,
}

/// How long a resolved PHP version is reused before `.php-version` is re-read.
const VERSION_TTL: Duration = Duration::from_secs(2);

/// Config and site table. Reloaded as soon as config.toml changes (one `stat`
/// per request, so `phpev link` takes effect on the very next request).
struct SiteCache {
    config: Arc<Config>,
    sites: Arc<Vec<Site>>,
    mtime: Option<SystemTime>,
}

impl Router {
    pub fn new(layout: Layout, pools: Arc<Pools>, metrics: Arc<Metrics>) -> Self {
        let config = Config::load(&layout.config_file()).unwrap_or_default();
        let sites = sites::all(&config);
        let mtime = std::fs::metadata(layout.config_file()).and_then(|m| m.modified()).ok();
        let cache = SiteCache {
            config: Arc::new(config),
            sites: Arc::new(sites),
            mtime,
        };
        Self {
            layout,
            pools,
            metrics,
            cache: Mutex::new(cache),
            versions: Mutex::new(HashMap::new()),
            htaccess: htaccess::Cache::default(),
        }
    }

    pub(crate) fn snapshot(&self) -> (Arc<Config>, Arc<Vec<Site>>) {
        // stat outside the lock; reload only when the file actually changed.
        let mtime = std::fs::metadata(self.layout.config_file())
            .and_then(|m| m.modified())
            .ok();
        {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if mtime == c.mtime {
                return (c.config.clone(), c.sites.clone());
            }
        }
        let Ok(config) = Config::load(&self.layout.config_file()) else {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            return (c.config.clone(), c.sites.clone()); // mid-write or invalid: keep the last good one
        };
        let sites = Arc::new(sites::all(&config));
        // `php_workers` may have been edited by hand while PHPev runs.
        self.pools.set_max(config.php_workers().into());
        let config = Arc::new(config);
        // A pinned PHP version may have changed with the config.
        self.versions.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.config = config;
        c.sites = sites;
        c.mtime = mtime;
        (c.config.clone(), c.sites.clone())
    }

    /// PHP version for a site, from the 2-second cache or `shim::resolve`.
    fn php_version(&self, site: &Path) -> Result<String, shim::Error> {
        if let Some((v, at)) = self.versions.lock().unwrap_or_else(|e| e.into_inner()).get(site) {
            if at.elapsed() < VERSION_TTL {
                return Ok(v.clone());
            }
        }
        let version = shim::resolve(self.layout.root(), site)?.version;
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(site.to_owned(), (version.clone(), Instant::now()));
        Ok(version)
    }
}

/// Binds 127.0.0.1 and ::1 (browsers try `*.localhost` on both); never
/// 0.0.0.0, so no firewall prompt (§10). With `tls`, connections are HTTPS.
/// Returns the bound addresses.
pub async fn listen(
    router: Arc<Router>,
    port: u16,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> io::Result<Vec<SocketAddr>> {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let https = acceptor.is_some();
    let mut bound = Vec::new();
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    bound.push(v4.local_addr()?);
    let mut listeners = vec![v4];
    match TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        Ok(v6) => {
            bound.push(v6.local_addr()?);
            listeners.push(v6);
        }
        Err(e) => log_warn!("router: [::1]:{port} unavailable ({e}); serving IPv4 only"),
    }
    for listener in listeners {
        let router = router.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, remote)) = listener.accept().await else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let router = router.clone();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| {
                        let router = router.clone();
                        async move {
                            // Captured before `req` moves into the handler; the query is never kept.
                            let started = Instant::now();
                            let host = request_host(&req);
                            let method = metrics::method_name(req.method());
                            let path = req.uri().path().to_owned();
                            let res = handle(&router, req, remote, https, port).await;
                            router.metrics.record(Record {
                                at_ms: metrics::now_ms(),
                                host,
                                method,
                                path,
                                status: res.status().as_u16(),
                                micros: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
                                bytes: response_bytes(&res),
                                php: res.extensions().get::<ServedByPhp>().is_some(),
                            });
                            Ok::<_, Infallible>(res)
                        }
                    });
                    let mut http = hyper::server::conn::http1::Builder::new();
                    match acceptor {
                        // Handshake failures (unknown host, untrusted client) just drop the connection.
                        Some(acceptor) => {
                            if let Ok(tls) = acceptor.accept(stream).await {
                                let _ = http.keep_alive(true).serve_connection(TokioIo::new(tls), service).await;
                            }
                        }
                        None => {
                            let _ = http
                                .keep_alive(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        }
                    }
                });
            }
        });
    }
    Ok(bound)
}

/// Body size if known before it is sent (no counting of streamed bodies).
fn response_bytes(res: &Response<Body>) -> Option<u64> {
    res.headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .or_else(|| hyper::body::Body::size_hint(res.body()).exact())
}

async fn handle(router: &Router, req: Request<Incoming>, remote: SocketAddr, https: bool, port: u16) -> Response<Body> {
    let host = request_host(&req);
    let (config, all) = router.snapshot();
    if host == "localhost" || host == "127.0.0.1" || host == "[::1]" {
        return dashboard(StatusCode::OK, &all, &config, None);
    }
    let Some(site) = sites::find(&all, &host, &config.tld).cloned() else {
        return dashboard(StatusCode::NOT_FOUND, &all, &config, Some(&host));
    };

    // Secured sites are HTTPS-only. 307, not 301: browsers cache 301 forever,
    // which would break the site after `phpev unsecure`.
    if site.secure && !https {
        let https_port = if config.ports.https == 443 {
            String::new()
        } else {
            format!(":{}", config.ports.https)
        };
        let target = format!(
            "https://{host}{https_port}{}",
            req.uri().path_and_query().map_or("/", |pq| pq.as_str())
        );
        return Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header(header::LOCATION, target)
            .body(empty())
            .unwrap_or_else(|_| internal());
    }

    let docroot = site.docroot();
    let Some(mut rel) = sanitize(req.uri().path()) else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };

    // `.htaccess` rewrite rules run first; REQUEST_URI stays the original.
    let mut query = None;
    let mut env = Vec::new();
    let mut fallback = true;
    let mut path = rel.join("/");
    if !rel.is_empty() && req.uri().path().ends_with('/') {
        path.push('/');
    }
    let facts = htaccess::Request {
        method: req.method().as_str(),
        path_and_query: req.uri().path_and_query().map_or("/", |pq| pq.as_str()),
        protocol: http_version(req.version()),
        host: &host,
        https,
        port,
        remote,
        headers: req.headers(),
    };
    match htaccess::rewrite(&router.htaccess, &docroot, &path, req.uri().query(), &facts) {
        Outcome::NoRules => {}
        Outcome::Serve { path, query: q, env: e } => {
            // Like Apache: with rewrite rules a missing file is a 404, not the front controller.
            fallback = false;
            let Some(r) = segments(&path) else {
                return text(StatusCode::NOT_FOUND, "Not Found");
            };
            rel = r;
            query = q;
            env = e;
        }
        Outcome::Redirect { status, location } => {
            return Response::builder()
                .status(status)
                .header(header::LOCATION, location)
                .body(empty())
                .unwrap_or_else(|_| internal());
        }
        Outcome::Status(status) => {
            return text(status, status.canonical_reason().unwrap_or("Error"));
        }
    }

    match route(&docroot, &rel, fallback) {
        Target::Static(file) => {
            let charset = htaccess::default_charset(&router.htaccess, &docroot, &file);
            serve_static(&req, &file, charset.as_deref()).await
        }
        Target::Php {
            script,
            script_name,
            path_info,
        } => {
            let version = match router.php_version(&site.path) {
                Ok(v) => v,
                Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, &format!("PHPev: {e}")),
            };
            let ctx = PhpRequest {
                docroot: &docroot,
                script: &script,
                script_name,
                path_info,
                query,
                env,
                host: &host,
                remote,
                https,
                server_port: port,
            };
            match router.pools.acquire(&router.layout, &version).await {
                Ok(lease) => {
                    let mut res = run_php(&router.pools, lease, req, ctx).await;
                    res.extensions_mut().insert(ServedByPhp);
                    res
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    text(StatusCode::SERVICE_UNAVAILABLE, &format!("PHPev: {e}"))
                }
                Err(e) => text(
                    StatusCode::BAD_GATEWAY,
                    &format!("PHPev: cannot start PHP {version}: {e}"),
                ),
            }
        }
        Target::NotFound => text(StatusCode::NOT_FOUND, "Not Found"),
    }
}

/// Host header (or URI authority) without port, lowercase.
fn request_host(req: &Request<Incoming>) -> String {
    let raw = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or("");
    let host = if raw.starts_with('[') {
        raw.split_once(']').map_or(raw, |(h, _)| h).to_owned() + "]"
    } else {
        raw.split(':').next().unwrap_or("").to_owned()
    };
    host.to_ascii_lowercase()
}

fn http_version(v: http::Version) -> &'static str {
    match v {
        http::Version::HTTP_09 => "HTTP/0.9",
        http::Version::HTTP_10 => "HTTP/1.0",
        http::Version::HTTP_2 => "HTTP/2.0",
        _ => "HTTP/1.1",
    }
}

// ---------------------------------------------------------------- routing

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Static(PathBuf),
    Php {
        script: PathBuf,
        script_name: String,
        path_info: String,
    },
    NotFound,
}

/// Percent-decodes the URL path into safe relative segments. `None` for
/// anything that could escape the docroot or reach hidden files: `..`,
/// dot-segments (except `.well-known`), `:` (drive letters, NTFS streams),
/// backslashes, NUL, `~` (8.3 aliases such as `ENV~1`), and trailing dots or
/// spaces (which Windows silently strips: `index.php.` opens `index.php`).
///
/// Rejecting `~` closes the 8.3 alias route to hidden files, so no canonical
/// path check is needed per request. Symlinks/junctions inside the docroot are
/// followed on purpose: Laravel's `public/storage` points outside `public/`.
fn sanitize(path: &str) -> Option<Vec<String>> {
    segments(&percent_decode(path)?)
}

/// `sanitize` for an already decoded path (the result of a rewrite).
fn segments(decoded: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        let hidden = seg.starts_with('.') && !(out.is_empty() && seg == ".well-known");
        if seg == ".." || hidden || seg.contains([':', '\\', '\0', '~']) || seg.ends_with(['.', ' ']) {
            return None;
        }
        out.push(seg.to_owned());
    }
    Some(out)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Front-controller routing (Laravel and plain PHP):
/// existing file → static, or run it if `.php`; `/x.php/extra` → run x.php with
/// PATH_INFO; directory → its index.php / index.html; otherwise the
/// docroot's index.php (only with `fallback`; off when `.htaccess` rules decide).
fn route(docroot: &Path, rel: &[String], fallback: bool) -> Target {
    let mut path = docroot.to_path_buf();
    for (i, seg) in rel.iter().enumerate() {
        path.push(seg);
        if seg.to_ascii_lowercase().ends_with(".php") && path.is_file() {
            let script_name = format!("/{}", rel[..=i].join("/"));
            let rest = &rel[i + 1..];
            let path_info = if rest.is_empty() {
                String::new()
            } else {
                format!("/{}", rest.join("/"))
            };
            return Target::Php {
                script: path,
                script_name,
                path_info,
            };
        }
    }
    let url = format!("/{}", rel.join("/"));
    if path.is_file() {
        return Target::Static(path);
    }
    if path.is_dir() {
        let index = path.join("index.php");
        if index.is_file() {
            let script_name = format!("{}/index.php", url.trim_end_matches('/'));
            return Target::Php {
                script: index,
                script_name,
                path_info: String::new(),
            };
        }
        if path.join("index.html").is_file() {
            return Target::Static(path.join("index.html"));
        }
    }
    let front = docroot.join("index.php");
    if fallback && front.is_file() {
        return Target::Php {
            script: front,
            script_name: "/index.php".into(),
            path_info: String::new(),
        };
    }
    Target::NotFound
}

// ---------------------------------------------------------------- static files

async fn serve_static(req: &Request<Incoming>, file: &Path, charset: Option<&str>) -> Response<Body> {
    let Ok(meta) = tokio::fs::metadata(file).await else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let etag = format!("\"{mtime:x}-{:x}\"", meta.len());
    let not_modified = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));

    let builder = Response::builder()
        .header(header::ETAG, &etag)
        // Development server: always revalidate, so edits show up on reload.
        .header(header::CACHE_CONTROL, "no-cache");
    if not_modified {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(empty())
            .unwrap_or_else(|_| internal());
    }
    let builder = builder
        .header(header::CONTENT_TYPE, content_type(file, charset))
        .header(header::CONTENT_LENGTH, meta.len());

    let body = if meta.len() <= INLINE_FILE_MAX {
        match tokio::fs::read(file).await {
            Ok(data) => full(data),
            Err(_) => return text(StatusCode::INTERNAL_SERVER_ERROR, "read error"),
        }
    } else {
        let (tx, rx) = mpsc::channel(4);
        let path = file.to_owned();
        tokio::spawn(async move {
            let Ok(mut f) = tokio::fs::File::open(&path).await else {
                return;
            };
            let mut buf = vec![0u8; STREAM_CHUNK];
            while let Ok(n) = f.read(&mut buf).await {
                if n == 0 || tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                    break;
                }
            }
        });
        ChannelBody(rx).boxed()
    };
    builder.body(body).unwrap_or_else(|_| internal())
}

/// Content-Type of a static file. As in Apache, only HTML and plain text get a
/// charset (`AddDefaultCharset` of the `.htaccess`, else UTF-8); scripts, styles
/// and CSV carry none, so the browser reads them in the encoding of the page
/// that uses them (a Shift-JIS project keeps working).
fn content_type(file: &Path, charset: Option<&str>) -> String {
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = |mime: &str| format!("{mime}; charset={}", charset.unwrap_or("utf-8"));
    match ext.as_str() {
        "html" | "htm" => text("text/html"),
        "txt" => text("text/plain"),
        // ES modules are always UTF-8.
        "mjs" => "text/javascript; charset=utf-8".into(),
        _ => static_mime(&ext).into(),
    }
}

fn static_mime(ext: &str) -> &'static str {
    match ext {
        "css" => "text/css",
        "js" => "text/javascript",
        "json" | "map" => "application/json",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------- PHP

struct PhpRequest<'a> {
    docroot: &'a Path,
    script: &'a Path,
    script_name: String,
    path_info: String,
    /// Query string after a rewrite; `None` keeps the request's.
    query: Option<String>,
    /// `E=` variables set by rewrite rules.
    env: Vec<(String, String)>,
    host: &'a str,
    remote: SocketAddr,
    https: bool,
    server_port: u16,
}

async fn run_php(pools: &Arc<Pools>, mut lease: Lease, req: Request<Incoming>, ctx: PhpRequest<'_>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    // PHP needs CONTENT_LENGTH up front; a chunked upload is buffered to learn it.
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let (content_length, buffered, streamed) = match declared {
        Some(n) => (n, None, Some(body)),
        None => match body.collect().await {
            Ok(b) => {
                let b = b.to_bytes();
                (b.len() as u64, Some(b), None)
            }
            Err(_) => {
                pools.release(lease, None).await;
                return text(StatusCode::BAD_REQUEST, "bad request body");
            }
        },
    };

    let params = php_params(&parts, &ctx, content_length);
    let is_head = parts.method == http::Method::HEAD;
    let streamed = streamed.filter(|_| content_length > 0);
    let reused = lease.conn.is_some();
    let mut conn = match lease.conn.take() {
        Some(c) => c,
        None => match TcpStream::connect((Ipv4Addr::LOCALHOST, lease.port)).await {
            Ok(c) => c,
            Err(e) => {
                pools.release(lease, None).await;
                return text(StatusCode::BAD_GATEWAY, &format!("PHPev: cannot reach php-cgi: {e}"));
            }
        },
    };
    let _ = conn.set_nodelay(true);

    // A kept-alive connection can be stale (worker restarted). Requests without a
    // body can simply be replayed on a fresh connection.
    let mut sent = send_request(&mut conn, &params, buffered.as_ref(), streamed).await;
    let port = lease.port;
    let mut php = Running {
        pools: pools.clone(),
        io: Some((lease, BufReader::new(conn))),
        drainable: false,
    };
    let mut first = match &sent {
        Ok(()) => php.next_event().await,
        Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
    };
    if first.is_err() && reused && content_length == 0 {
        match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
            Ok(mut fresh) => {
                let _ = fresh.set_nodelay(true);
                sent = send_request(&mut fresh, &params, None, None).await;
                *php.reader() = BufReader::new(fresh);
                first = match sent {
                    Ok(()) => php.next_event().await,
                    Err(e) => Err(e),
                };
            }
            Err(e) => first = Err(e),
        }
    }

    // Collect STDOUT until the CGI head is complete.
    let mut head_buf = Vec::new();
    let mut event = first;
    let (head, body_start, ended) = loop {
        match event {
            Ok(Event::Stdout(data)) => {
                head_buf.extend_from_slice(&data);
                if let Some((head, at)) = fastcgi::parse_head(&head_buf) {
                    break (head, at, false);
                }
            }
            Ok(Event::Stderr(data)) => log_warn!("php stderr: {}", String::from_utf8_lossy(&data).trim()),
            Ok(Event::End { .. }) => {
                if head_buf.is_empty() {
                    php.release(true).await;
                    return text(StatusCode::BAD_GATEWAY, "PHPev: php-cgi returned no response");
                }
                // Output without a header terminator: treat it all as body.
                break (
                    fastcgi::Head {
                        status: 200,
                        headers: Vec::new(),
                    },
                    0,
                    true,
                );
            }
            Err(e) => {
                php.release(false).await;
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("PHPev: php-cgi connection failed: {e}"),
                );
            }
        }
        event = php.next_event().await;
    };

    // Keep reading while PHP keeps producing without pausing: most responses
    // finish here and go out with Content-Length, no channel, no extra task.
    let mut body_buf = head_buf.split_off(body_start);
    let mut ended = ended;
    while !ended && body_buf.len() <= INLINE_RESPONSE_MAX {
        // fill_buf is cancel-safe (consumes nothing); read_event is not, so
        // only the wait for the *next* record is bounded by the timeout.
        match tokio::time::timeout(STREAM_AFTER_PAUSE, php.reader().fill_buf()).await {
            Err(_) => break,
            Ok(Err(e)) => {
                php.release(false).await;
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("PHPev: php-cgi connection failed: {e}"),
                );
            }
            Ok(Ok(_)) => {}
        }
        match php.next_event().await {
            Ok(Event::Stdout(data)) => body_buf.extend_from_slice(&data),
            Ok(Event::Stderr(data)) => log_warn!("php stderr: {}", String::from_utf8_lossy(&data).trim()),
            Ok(Event::End { .. }) => ended = true,
            Err(e) => {
                php.release(false).await;
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("PHPev: php-cgi connection failed: {e}"),
                );
            }
        }
    }

    let mut builder = Response::builder().status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::OK));
    for (name, value) in &head.headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        if name == header::CONNECTION || name == header::TRANSFER_ENCODING {
            continue;
        }
        if let Ok(value) = HeaderValue::from_str(value) {
            builder = builder.header(name, value);
        }
    }

    if ended {
        php.release(true).await;
        let has_length = head
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-length"));
        if !has_length && !is_head {
            builder = builder.header(header::CONTENT_LENGTH, body_buf.len());
        }
        return builder.body(full(body_buf)).unwrap_or_else(|_| internal());
    }

    let (lease, mut reader) = php.into_parts();
    let (tx, rx) = mpsc::channel::<Bytes>(8);
    let first_chunk = Bytes::from(body_buf);
    let pools = pools.clone();
    tokio::spawn(async move {
        if !first_chunk.is_empty() && tx.send(first_chunk).await.is_err() {
            // Client went away: drop the connection; PHP aborts at its next output.
            pools.release(lease, None).await;
            return;
        }
        loop {
            match fastcgi::read_event(&mut reader).await {
                Ok(Event::Stdout(data)) => {
                    if tx.send(Bytes::from(data)).await.is_err() {
                        pools.release(lease, None).await;
                        return;
                    }
                }
                Ok(Event::Stderr(data)) => log_warn!("php stderr: {}", String::from_utf8_lossy(&data).trim()),
                Ok(Event::End { .. }) => {
                    pools.release(lease, Some(reader.into_inner())).await;
                    return;
                }
                Err(_) => {
                    pools.release(lease, None).await;
                    return;
                }
            }
        }
    });
    builder.body(ChannelBody(rx).boxed()).unwrap_or_else(|_| internal())
}

/// The lease and FastCGI connection of a request sent to PHP. hyper drops the
/// request of a client that went away; dropped like that while PHP is still at
/// work, this hands the connection to `drain`, so the worker normally takes no
/// new request before PHP has finished this one (exceptions: a script that
/// streams is cut off after `DRAIN_OUTPUT_GRACE`, and see `drainable`).
struct Running {
    pools: Arc<Pools>,
    /// Present until `release` or `into_parts`.
    io: Option<(Lease, BufReader<TcpStream>)>,
    /// The request was sent completely and no record is half read
    /// (`read_event` is not cancel-safe): only then can a drain take over.
    /// Cancelled mid-record (PHP is writing at that very moment), the worker
    /// is freed at once and PHP stops at its next write; accepted as rare.
    drainable: bool,
}

impl Running {
    fn reader(&mut self) -> &mut BufReader<TcpStream> {
        &mut self.io.as_mut().expect("taken only by release or into_parts").1
    }

    /// The next record; call only once the request was sent completely. The
    /// wait for data (PHP at work) is the drainable part.
    async fn next_event(&mut self) -> io::Result<Event> {
        let reader = &mut self.io.as_mut().expect("taken only by release or into_parts").1;
        self.drainable = true;
        let ready = reader.fill_buf().await.map(|_| ());
        self.drainable = false;
        ready?;
        let event = fastcgi::read_event(reader).await;
        // After END_REQUEST there is nothing left to drain.
        self.drainable = matches!(event, Ok(Event::Stdout(_) | Event::Stderr(_)));
        event
    }

    /// Gives the worker back, with the connection only if the response was
    /// read to the end.
    async fn release(self, keep_conn: bool) {
        let pools = self.pools.clone();
        let (lease, reader) = self.into_parts();
        pools.release(lease, keep_conn.then(|| reader.into_inner())).await;
    }

    fn into_parts(mut self) -> (Lease, BufReader<TcpStream>) {
        self.io.take().expect("taken only by release or into_parts")
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Not drainable: dropping both closes the connection and frees the worker.
        let Some((lease, reader)) = self.io.take().filter(|_| self.drainable) else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(drain(self.pools.clone(), lease, reader));
        }
    }
}

/// Reads a cancelled request to its end in the background, then gives the
/// worker back, with the connection if PHP ended the request.
async fn drain(pools: Arc<Pools>, lease: Lease, mut reader: BufReader<TcpStream>) {
    let name = format!("php-cgi {} #{}", lease.version, lease.id);
    log_info!("{name}: browser left; letting the script finish");
    let started = Instant::now();
    let drained = discard_until_end(&mut reader, DRAIN_OUTPUT_GRACE).await;
    let secs = started.elapsed().as_secs_f64();
    match drained {
        Drained::Ended => log_info!("{name}: script finished after {secs:.1}s; connection kept"),
        Drained::Cut => log_info!("{name}: script still streaming after {secs:.1}s; connection cut"),
        Drained::Lost => log_info!("{name}: connection lost after {secs:.1}s"),
    }
    let conn = (drained == Drained::Ended).then(|| reader.into_inner());
    pools.release(lease, conn).await;
}

#[derive(Debug, PartialEq, Eq)]
enum Drained {
    /// END_REQUEST arrived: the connection is ready for the next request.
    Ended,
    /// Output without END_REQUEST for the whole grace: streaming to nobody.
    Cut,
    /// Read error.
    Lost,
}

/// Reads and drops records until END_REQUEST. No time limit while PHP is
/// silent: a heavy report or import may run for many minutes. Once output
/// arrives, END_REQUEST must follow within `grace` (counted from the first
/// output, not reset by more), else the script streams to nobody.
async fn discard_until_end<R: AsyncRead + Unpin>(reader: &mut R, grace: Duration) -> Drained {
    let mut deadline = None;
    loop {
        let next = fastcgi::read_event(&mut *reader);
        let event = match deadline {
            None => next.await,
            Some(at) => match tokio::time::timeout_at(at, next).await {
                Ok(event) => event,
                Err(_) => return Drained::Cut,
            },
        };
        match event {
            Ok(Event::Stdout(_)) => {
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + grace);
            }
            Ok(Event::Stderr(data)) => log_warn!("php stderr: {}", String::from_utf8_lossy(&data).trim()),
            Ok(Event::End { .. }) => return Drained::Ended,
            Err(_) => return Drained::Lost,
        }
    }
}

async fn send_request(
    conn: &mut TcpStream,
    params: &Params,
    buffered: Option<&Bytes>,
    streamed: Option<Incoming>,
) -> io::Result<()> {
    let no_body = buffered.is_none_or(|b| b.is_empty()) && streamed.is_none();
    fastcgi::begin(conn, params, no_body).await?;
    if no_body {
        return conn.flush().await;
    }
    if let Some(data) = buffered {
        fastcgi::stdin(conn, data).await?;
    }
    if let Some(mut body) = streamed {
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(io::Error::other)?;
            if let Some(data) = frame.data_ref() {
                fastcgi::stdin(conn, data).await?;
            }
        }
    }
    fastcgi::stdin(conn, &[]).await?;
    conn.flush().await
}

fn php_params(parts: &http::request::Parts, ctx: &PhpRequest<'_>, content_length: u64) -> Params {
    let mut p = Params::default();
    let uri = &parts.uri;
    let request_uri = uri.path_and_query().map_or("/", |pq| pq.as_str());
    let docroot = ctx.docroot.to_string_lossy();
    let script = ctx.script.to_string_lossy();
    p.add("GATEWAY_INTERFACE", "CGI/1.1")
        .add("SERVER_SOFTWARE", concat!("PHPev/", env!("CARGO_PKG_VERSION")))
        .add("SERVER_PROTOCOL", format!("{:?}", parts.version))
        .add("SERVER_NAME", ctx.host)
        .add("SERVER_ADDR", "127.0.0.1")
        .add("SERVER_PORT", ctx.server_port.to_string())
        .add("REQUEST_SCHEME", if ctx.https { "https" } else { "http" })
        .add("REQUEST_METHOD", parts.method.as_str())
        .add("REQUEST_URI", request_uri)
        .add(
            "QUERY_STRING",
            ctx.query.as_deref().unwrap_or_else(|| uri.query().unwrap_or("")),
        )
        .add("DOCUMENT_ROOT", docroot.as_bytes())
        .add("DOCUMENT_URI", &ctx.script_name)
        .add("SCRIPT_NAME", &ctx.script_name)
        .add("SCRIPT_FILENAME", script.as_bytes())
        .add("PHP_SELF", format!("{}{}", ctx.script_name, ctx.path_info))
        .add("REMOTE_ADDR", ctx.remote.ip().to_string())
        .add("REMOTE_PORT", ctx.remote.port().to_string())
        // php-cgi refuses to run without it (cgi.force_redirect).
        .add("REDIRECT_STATUS", "200")
        .add("HTTPS", if ctx.https { "on" } else { "" })
        .add(
            "CONTENT_LENGTH",
            if content_length > 0 {
                content_length.to_string()
            } else {
                String::new()
            },
        );
    if !ctx.path_info.is_empty() {
        p.add("PATH_INFO", &ctx.path_info);
    }
    for (name, value) in &ctx.env {
        p.add(name, value);
    }
    if let Some(ct) = parts.headers.get(header::CONTENT_TYPE) {
        p.add("CONTENT_TYPE", ct.as_bytes());
    }
    for (name, value) in &parts.headers {
        if name == header::CONTENT_TYPE || name == header::CONTENT_LENGTH {
            continue;
        }
        // HTTP_PROXY would let a request header poison outgoing proxies ("httpoxy").
        if name.as_str().eq_ignore_ascii_case("proxy") {
            continue;
        }
        let key = format!("HTTP_{}", name.as_str().to_ascii_uppercase().replace('-', "_"));
        p.add(&key, value.as_bytes());
    }
    p
}

// ---------------------------------------------------------------- dashboard of sites

/// Site list at http://localhost, and the 404 page for unknown hosts.
fn dashboard(status: StatusCode, sites: &[Site], config: &Config, unknown: Option<&str>) -> Response<Body> {
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><title>PHPev</title>\
         <style>body{font:15px system-ui,sans-serif;max-width:720px;margin:40px auto;padding:0 16px}\
         td{padding:4px 12px 4px 0}code{color:#666}</style><h1>PHPev</h1>",
    );
    if let Some(host) = unknown {
        html += &format!("<p>No site is configured for <b>{}</b>.</p>", escape(host));
    }
    if sites.is_empty() {
        html += "<p>No sites yet. Run <code>phpev link</code> in a project folder.</p>";
    } else {
        html += "<table>";
        for s in sites {
            let scheme = if s.secure { "https" } else { "http" };
            let url = format!("{scheme}://{}", s.host(&config.tld));
            html += &format!(
                "<tr><td><a href=\"{u}\">{u}</a></td><td><code>{}</code></td></tr>",
                escape(&s.path.to_string_lossy()),
                u = escape(&url)
            );
        }
        html += "</table>";
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(full(html))
        .unwrap_or_else(|_| internal())
}

#[cfg(test)]
mod tests {
    use super::content_type;
    use std::path::Path;

    #[test]
    fn charset_only_on_html_and_text() {
        let ct = |f: &str, c: Option<&str>| content_type(Path::new(f), c);
        assert_eq!(ct("a.html", None), "text/html; charset=utf-8");
        assert_eq!(ct("a.html", Some("shift_jis")), "text/html; charset=shift_jis");
        assert_eq!(ct("a.TXT", Some("shift_jis")), "text/plain; charset=shift_jis");
        // Like Apache: scripts and styles carry no charset, the page decides.
        assert_eq!(ct("a.js", Some("shift_jis")), "text/javascript");
        assert_eq!(ct("a.css", None), "text/css");
        assert_eq!(ct("a.csv", Some("shift_jis")), "text/csv");
        assert_eq!(ct("a.mjs", Some("shift_jis")), "text/javascript; charset=utf-8");
        assert_eq!(ct("a.png", Some("shift_jis")), "image/png");
    }

    use super::*;
    use crate::pool::tests::{with_pools, TempDir, VERSION};

    fn segs(p: &str) -> Option<Vec<String>> {
        sanitize(p)
    }

    #[test]
    fn sanitize_rejects_escapes_and_hidden_files() {
        assert_eq!(segs("/css/app.css").unwrap(), ["css", "app.css"]);
        assert_eq!(segs("/a%20b/").unwrap(), ["a b"]);
        assert_eq!(segs("/.well-known/acme").unwrap(), [".well-known", "acme"]);
        for bad in [
            "/../x",
            "/%2e%2e/x",
            "/.env",
            "/a/.git/config",
            "/ENV~1",
            "/index.php.",
            "/x%5c..%5cy",
            "/c:/w",
            "/a%00b",
            "/x/.well-known",
            "/bad%zz",
        ] {
            assert!(segs(bad).is_none(), "{bad} should be rejected");
        }
    }

    #[test]
    fn routing() {
        let root = std::env::temp_dir().join(format!("phpev-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(r"public\css")).unwrap();
        std::fs::create_dir_all(root.join(r"public\admin")).unwrap();
        std::fs::create_dir_all(root.join(r"public\docs")).unwrap();
        for f in [
            r"public\index.php",
            r"public\css\app.css",
            r"public\info.php",
            r"public\admin\index.php",
            r"public\docs\index.html",
        ] {
            std::fs::write(root.join(f), "").unwrap();
        }
        let doc = root.join("public");
        let r = |p: &str| route(&doc, &sanitize(p).unwrap(), true);

        assert_eq!(r("/css/app.css"), Target::Static(doc.join(r"css\app.css")));
        assert!(matches!(r("/users/42"), Target::Php { script_name, .. } if script_name == "/index.php"));
        assert!(matches!(r("/"), Target::Php { script_name, .. } if script_name == "/index.php"));
        assert!(matches!(r("/info.php/a/b"), Target::Php { script_name, path_info, .. }
            if script_name == "/info.php" && path_info == "/a/b"));
        assert!(matches!(r("/admin/"), Target::Php { script_name, .. } if script_name == "/admin/index.php"));
        assert_eq!(r("/docs"), Target::Static(doc.join(r"docs\index.html")));
        // Without the fallback (rewrite rules decided), a missing file is not found.
        assert_eq!(route(&doc, &sanitize("/users/42").unwrap(), false), Target::NotFound);
        assert!(matches!(
            route(&doc, &sanitize("/").unwrap(), false),
            Target::Php { .. }
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// One FastCGI record of `kind` (3 END_REQUEST, 6 STDOUT, 7 STDERR) for request 1.
    fn record(kind: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![1, kind, 0, 1];
        out.extend_from_slice(&(content.len() as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(content);
        out
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drain_waits_out_silence_but_not_endless_output() {
        let grace = Duration::from_millis(200);

        // Silent (stderr aside) far longer than the grace, then done: read to the end.
        let (mut php, mut conn) = tokio::io::duplex(1024);
        let script = tokio::spawn(async move {
            php.write_all(&record(7, b"notice")).await.unwrap();
            tokio::time::sleep(grace * 3).await;
            php.write_all(&record(6, b"out")).await.unwrap();
            tokio::time::sleep(grace / 4).await;
            php.write_all(&record(3, &[0; 8])).await.unwrap();
            php
        });
        assert_eq!(discard_until_end(&mut conn, grace).await, Drained::Ended);
        drop(script.await.unwrap());

        // Output that does not end within the grace: given up.
        let (mut php, mut conn) = tokio::io::duplex(1024);
        php.write_all(&record(6, b"tick")).await.unwrap();
        let started = Instant::now();
        assert_eq!(discard_until_end(&mut conn, grace).await, Drained::Cut);
        assert!(started.elapsed() >= grace);

        // Connection lost.
        drop(php);
        assert_eq!(discard_until_end(&mut conn, grace).await, Drained::Lost);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drain_grace_is_not_reset_by_more_output() {
        let grace = Duration::from_millis(200);
        // Output every half grace for three graces, then END_REQUEST.
        let (mut php, mut conn) = tokio::io::duplex(4096);
        let script = tokio::spawn(async move {
            for _ in 0..6 {
                php.write_all(&record(6, b"tick")).await.unwrap();
                tokio::time::sleep(grace / 2).await;
            }
            php.write_all(&record(3, &[0; 8])).await.unwrap();
            php
        });
        let started = Instant::now();
        assert_eq!(discard_until_end(&mut conn, grace).await, Drained::Cut);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= grace && elapsed < grace * 2,
            "cut after one grace, not {elapsed:?}"
        );
        drop(script.await.unwrap());
    }

    /// Needs PHP 7.4.33 in the PHPev home (`cargo test -- --ignored`); runs
    /// scripts from a temp folder on php-cgi workers it stops at the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn cancelled_requests_are_drained_on_real_php_cgi() {
        // Removed after `with_pools` stopped php-cgi, also when the test fails.
        let dir = TempDir::new("phpev-drain");
        let path = dir.0.clone();
        with_pools(move |pools| cancelled_requests(pools, path)).await;
    }

    async fn cancelled_requests(pools: Arc<Pools>, dir: PathBuf) {
        let layout = Layout::resolve().unwrap();
        let script = |name: &str, code: &str| {
            let path = dir.join(name);
            std::fs::write(&path, code).unwrap();
            path
        };
        let slow = script("slow.php", "<?php sleep(2); echo 'slow';");
        // Runs 30 s unless something stops it.
        let stream = script(
            "stream.php",
            "<?php for ($i = 0; $i < 300; $i++) { echo \"tick\\n\"; flush(); usleep(100000); }",
        );
        let fast = script("fast.php", "<?php echo 'fast';");
        let settle = Duration::from_secs(5);

        // Cancelled before the request went out: the worker is free at once, without the connection.
        let lease = pools.acquire(&layout, VERSION).await.unwrap();
        let conn = connect(lease.port).await;
        drop(Running {
            pools: pools.clone(),
            io: Some((lease, BufReader::new(conn))),
            drainable: false,
        });
        let c = pools
            .wait_counts(VERSION, Duration::from_secs(1), |c| c.busy == 0)
            .await;
        assert_eq!((c.busy, c.kept), (0, 0));

        // Cancelled while PHP works silently: the worker stays leased until the
        // script ends, then comes back with its connection, which still works.
        let mut php = start(&pools, &layout, &slow).await;
        // Nothing but warnings (STDERR) while PHP sleeps.
        let quiet = tokio::time::timeout(Duration::from_millis(300), async {
            while let Ok(Event::Stderr(_)) = php.next_event().await {}
        })
        .await;
        assert!(quiet.is_err() && php.drainable);
        drop(php);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(pools.counts(VERSION).await.busy, 1, "still draining");
        let c = pools.wait_counts(VERSION, settle, |c| c.busy == 0).await;
        assert_eq!((c.busy, c.kept), (0, 1));
        let mut leases = [
            pools.acquire(&layout, VERSION).await.unwrap(),
            pools.acquire(&layout, VERSION).await.unwrap(),
        ];
        let kept = leases
            .iter_mut()
            .find_map(|l| l.conn.take())
            .expect("a kept connection");
        assert_eq!(run(kept, &fast).await, "fast");
        for lease in leases {
            pools.release(lease, None).await;
        }

        // Cancelled while the script streams: cut off after the grace. PHP stops
        // at its next write, so the worker takes a new request right away.
        let mut php = start(&pools, &layout, &stream).await;
        let first = loop {
            match php.next_event().await {
                Ok(Event::Stderr(_)) => continue,
                other => break other,
            }
        };
        assert!(matches!(first, Ok(Event::Stdout(_))));
        let port = php.io.as_ref().unwrap().0.port;
        let cancelled = Instant::now();
        drop(php);
        tokio::time::sleep(DRAIN_OUTPUT_GRACE / 2).await;
        assert_eq!(pools.counts(VERSION).await.busy, 1, "within the grace");
        let c = pools.wait_counts(VERSION, settle, |c| c.busy == 0).await;
        assert_eq!((c.busy, c.kept), (0, 0));
        assert!(cancelled.elapsed() >= DRAIN_OUTPUT_GRACE);
        let answer = tokio::time::timeout(settle, run(connect(port).await, &fast)).await;
        assert_eq!(answer.expect("the streaming script was stopped"), "fast");
    }

    /// Needs PHP 7.4.33 in the PHPev home (`cargo test -- --ignored`). The
    /// original bug's path: the browser closes the connection while PHP runs,
    /// hyper drops `run_php`, and the worker must still come back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn a_closed_browser_connection_is_drained_through_hyper() {
        let dir = TempDir::new("phpev-hyper-drain");
        let path = dir.0.clone();
        with_pools(move |pools| closed_browser(pools, path)).await;
    }

    async fn closed_browser(pools: Arc<Pools>, dir: PathBuf) {
        let layout = Layout::resolve().unwrap();
        std::fs::write(dir.join("slow.php"), "<?php sleep(2); echo 'slow';").unwrap();
        pools.ensure_min(&layout, VERSION).await.unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn({
            let pools = pools.clone();
            async move {
                let (stream, remote) = listener.accept().await.unwrap();
                let service = service_fn(move |req| {
                    let (pools, layout, dir) = (pools.clone(), layout.clone(), dir.clone());
                    async move {
                        let script = dir.join("slow.php");
                        let lease = pools.acquire(&layout, VERSION).await.unwrap();
                        let ctx = PhpRequest {
                            docroot: &dir,
                            script: &script,
                            script_name: "/slow.php".into(),
                            path_info: String::new(),
                            query: None,
                            env: Vec::new(),
                            host: "drain.test",
                            remote,
                            https: false,
                            server_port: port,
                        };
                        Ok::<_, Infallible>(run_php(&pools, lease, req, ctx).await)
                    }
                });
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
            }
        });

        let mut browser = connect(port).await;
        browser
            .write_all(b"GET /slow.php HTTP/1.1\r\nHost: drain.test\r\n\r\n")
            .await
            .unwrap();
        let c = pools
            .wait_counts(VERSION, Duration::from_secs(2), |c| c.busy == 1)
            .await;
        assert_eq!(c.busy, 1, "PHP runs the request");
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(browser);
        let served = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("hyper saw the browser leave");
        assert!(served.unwrap().is_err(), "the request was cut off, not answered");
        assert_eq!(pools.counts(VERSION).await.busy, 1, "the worker waits for the script");
        let c = pools
            .wait_counts(VERSION, Duration::from_secs(5), |c| c.busy == 0)
            .await;
        assert_eq!((c.busy, c.kept), (0, 1));
    }

    async fn connect(port: u16) -> TcpStream {
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap()
    }

    fn params(script: &Path) -> Params {
        let mut p = Params::default();
        p.add("GATEWAY_INTERFACE", "CGI/1.1")
            .add("SERVER_PROTOCOL", "HTTP/1.1")
            .add("REQUEST_METHOD", "GET")
            .add("SCRIPT_FILENAME", script.to_string_lossy().as_bytes())
            .add("REDIRECT_STATUS", "200");
        p
    }

    /// Leases a worker and sends it a GET for `script`.
    async fn start(pools: &Arc<Pools>, layout: &Layout, script: &Path) -> Running {
        let mut lease = pools.acquire(layout, VERSION).await.unwrap();
        let mut conn = match lease.conn.take() {
            Some(c) => c,
            None => connect(lease.port).await,
        };
        send_request(&mut conn, &params(script), None, None).await.unwrap();
        Running {
            pools: pools.clone(),
            io: Some((lease, BufReader::new(conn))),
            drainable: false,
        }
    }

    /// Runs `script` on `conn` and returns the body PHP sent.
    async fn run(mut conn: TcpStream, script: &Path) -> String {
        send_request(&mut conn, &params(script), None, None).await.unwrap();
        let mut reader = BufReader::new(conn);
        let mut out = Vec::new();
        loop {
            match fastcgi::read_event(&mut reader).await.unwrap() {
                Event::Stdout(data) => out.extend_from_slice(&data),
                Event::Stderr(_) => {}
                Event::End { .. } => break,
            }
        }
        let (_, at) = fastcgi::parse_head(&out).expect("CGI head");
        String::from_utf8_lossy(&out[at..]).into_owned()
    }
}
