//! FrankenPHP for Rust: runs PHP inside a Rust server through PHP's SAPI.
//!
//! [`Php::start`] starts PHP once per process, with a pool of PHP threads (PHP
//! must be built thread-safe, ZTS). It serves requests in two modes:
//!
//! - [`Php::handle`], classic mode: each request runs the front controller
//!   (`public/index.php`) from a fresh PHP request, like php-fpm.
//! - [`Php::handle_worker`], worker mode: long-running PHP scripts take requests
//!   one at a time with `frankenphp_handle_request()`, as in FrankenPHP, so
//!   Laravel Octane's `frankenphp-worker.php` runs unchanged.
//!
//! Files in the public directory are served directly. [`cli`] runs a script
//! as PHP's CLI would, such as `artisan`.
//!
//! The request body streams into PHP and the response streams out, so uploads
//! and streamed responses work.

use std::convert::Infallible;
use std::ffi::{CString, c_char, c_int};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{io, ptr, thread};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::response::{IntoResponse, Response};
use bytes::{Buf, Bytes};
use ext_php_rs::embed::{
    Embed, PhpThreadGuard, RequestInfo, Sapi, SapiHeader, SapiHeaders, SendHeadersResult, ServerContext,
    ServerVarRegistrar, ext_php_rs_sapi_startup,
};
use ext_php_rs::ffi::{
    ZEND_RESULT_CODE_SUCCESS, ext_php_rs_sapi_globals, php_module_startup, php_request_shutdown, php_request_startup,
    sapi_startup, zend_module_entry,
};
use futures_util::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version, header};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;
use tower_http::services::ServeFile;

mod env;
mod worker;

unsafe extern "C" {
    fn sapi_send_headers() -> c_int;
    // src/sapi.c
    fn php_sapi_module() -> *mut zend_module_entry;
    fn php_sapi_cli(argc: c_int, argv: *mut *mut c_char) -> c_int;
}

/// INI settings applied before the application's own. Errors go to the
/// server's log rather than into responses.
pub const DEFAULT_INI: &str = "display_errors=0
log_errors=1
html_errors=0
output_buffering=4096
max_execution_time=0
memory_limit=512M
variables_order=EGPCS
";

/// How to run PHP.
#[derive(Debug, Clone)]
pub struct Config {
    /// The public directory, such as a Laravel app's `public`.
    pub public_dir: PathBuf,
    /// The front controller every request that isn't a file runs, relative to `public_dir`.
    pub script: String,
    /// How many PHP threads serve requests at once.
    pub threads: usize,
    /// INI settings, one `key=value` per line.
    pub ini: String,
    /// Other directories whose files are served, ahead of `public_dir`, such as
    /// the Rust app's own `public` directory.
    pub other_public_dirs: Vec<PathBuf>,
    /// Long-running worker scripts for [`Php::handle_worker`], if any.
    pub worker: Option<WorkerConfig>,
}

/// Worker mode: `threads` PHP threads each run `script`, which calls
/// `frankenphp_handle_request()` in a loop. A script that ends, as Octane's
/// does after `MAX_REQUESTS`, starts again.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub script: PathBuf,
    pub threads: usize,
    /// Variables added to `$_SERVER` for the script and its requests, such as
    /// Octane's `APP_BASE_PATH`. `FRANKENPHP_WORKER` is always set.
    pub env: Vec<(String, String)>,
}

impl Config {
    pub fn new(public_dir: impl Into<PathBuf>) -> Self {
        Self {
            public_dir: public_dir.into(),
            script: "index.php".into(),
            threads: thread::available_parallelism().map_or(2, |n| n.get() * 2),
            ini: DEFAULT_INI.into(),
            other_public_dirs: Vec::new(),
            worker: None,
        }
    }
}

/// Variables to add to `$_SERVER` for one request, put in the request's
/// extensions, such as `HTTPS` when a proxy says the visitor used it. They
/// win over the request's own.
#[derive(Debug, Clone, Default)]
pub struct ServerVars(pub Vec<(String, String)>);

/// A running PHP. Cheap to clone; every clone shares the same PHP threads.
#[derive(Clone)]
pub struct Php {
    jobs: crossbeam_channel::Sender<Job>,
    worker_jobs: Option<crossbeam_channel::Sender<Job>>,
    public_dir: PathBuf,
    public_dirs: Vec<PathBuf>,
    script: PathBuf,
}

static STARTED: OnceLock<()> = OnceLock::new();

impl Php {
    /// Starts PHP and its request threads. PHP runs once per process, so this
    /// may only be called once.
    pub fn start(config: Config) -> io::Result<Php> {
        if STARTED.set(()).is_err() {
            return Err(io::Error::other("PHP is already running in this process"));
        }
        let public_dir = config.public_dir.canonicalize()?;
        let script = public_dir.join(&config.script);
        if !script.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} not found", script.display()),
            ));
        }

        // The thread that starts PHP owns its main thread-local state, so it stays alive.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let ini = CString::new(config.ini).map_err(io::Error::other)?;
        thread::Builder::new().name("php-main".into()).spawn(move || {
            let module = Box::leak(Box::new(Server::build_module().expect("valid SAPI names")));
            let started = unsafe {
                ext_php_rs_sapi_startup();
                sapi_startup(module);
                // sapi_startup clears ini_entries, so they're set after it.
                module.ini_entries = ini.into_raw();
                module.read_cookies = Some(read_cookies);
                php_module_startup(module, php_sapi_module()) == ZEND_RESULT_CODE_SUCCESS
            };
            if started {
                env::install();
            }
            let _ = ready_tx.send(started);
            loop {
                thread::park();
            }
        })?;
        if !ready_rx.recv().unwrap_or(false) {
            return Err(io::Error::other("PHP failed to start"));
        }

        let (jobs, queue) = crossbeam_channel::unbounded::<Job>();
        for n in 0..config.threads.max(1) {
            let queue = queue.clone();
            let script = script.clone();
            thread::Builder::new().name(format!("php-{n}")).spawn(move || {
                let _php = PhpThreadGuard::new();
                for job in queue {
                    run_classic(&script, job);
                }
            })?;
        }

        let worker_jobs = match config.worker {
            Some(worker) => Some(worker::start(worker, &script, &public_dir)?),
            None => None,
        };

        let mut public_dirs: Vec<PathBuf> = config
            .other_public_dirs
            .iter()
            .filter_map(|dir| dir.canonicalize().ok())
            .collect();
        public_dirs.push(public_dir.clone());
        Ok(Php {
            jobs,
            worker_jobs,
            public_dir,
            public_dirs,
            script,
        })
    }

    /// Serves a request: a file from the public directory, or else the front controller.
    pub async fn handle(&self, request: Request) -> Response {
        if let Some(file) = self.public_file(request.uri().path()) {
            return ServeFile::new(file).oneshot(request).await.into_response();
        }
        self.run(request).await
    }

    /// Serves a request: a file from the public directory, or else a worker.
    /// Without workers, it runs the front controller as [`handle`](Self::handle) does.
    pub async fn handle_worker(&self, request: Request) -> Response {
        if let Some(file) = self.public_file(request.uri().path()) {
            return ServeFile::new(file).oneshot(request).await.into_response();
        }
        match &self.worker_jobs {
            Some(jobs) => self.dispatch(jobs, request).await,
            None => self.run(request).await,
        }
    }

    /// Whether worker mode is running.
    pub fn has_workers(&self) -> bool {
        self.worker_jobs.is_some()
    }

    /// Runs the front controller for a request, even when it names a public file.
    pub async fn run(&self, request: Request) -> Response {
        self.dispatch(&self.jobs, request).await
    }

    async fn dispatch(&self, jobs: &crossbeam_channel::Sender<Job>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let (body_tx, body_rx) = mpsc::channel::<Bytes>(8);
        let (head_tx, head_rx) = oneshot::channel();
        let (out_tx, out_rx) = mpsc::channel::<Bytes>(16);

        tokio::spawn(async move {
            let mut stream = body.into_data_stream();
            while let Some(Ok(chunk)) = stream.next().await {
                if body_tx.send(chunk).await.is_err() {
                    break;
                }
            }
        });

        let extra = parts
            .extensions
            .get::<ServerVars>()
            .map(|vars| vars.0.clone())
            .unwrap_or_default();
        let job = Job {
            extra,
            remote: parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|info| info.0),
            method: parts.method,
            uri: parts.uri,
            version: parts.version,
            headers: parts.headers,
            body: body_rx,
            head: head_tx,
            out: out_tx,
            public_dir: self.public_dir.clone(),
        };
        if jobs.send(job).is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let Ok(head) = head_rx.await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let mut response = Response::new(Body::from_stream(ReceiverStream::new(out_rx).map(Ok::<_, Infallible>)));
        *response.status_mut() = StatusCode::from_u16(head.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        *response.headers_mut() = head.headers;
        response
    }

    /// The path of the front controller.
    pub fn script(&self) -> &Path {
        &self.script
    }

    /// The file in a public directory that a request path names, if any.
    pub fn public_file(&self, path: &str) -> Option<PathBuf> {
        let relative = path.trim_start_matches('/');
        if relative.is_empty() || relative.ends_with(".php") || relative.split('/').any(|part| part == "..") {
            return None;
        }
        self.public_dirs.iter().find_map(|dir| {
            let file = dir.join(relative).canonicalize().ok()?;
            (file.starts_with(dir) && file.is_file()).then_some(file)
        })
    }
}

/// A request handed to a PHP thread.
struct Job {
    extra: Vec<(String, String)>,
    method: Method,
    uri: http::Uri,
    version: Version,
    headers: HeaderMap,
    remote: Option<SocketAddr>,
    public_dir: PathBuf,
    body: mpsc::Receiver<Bytes>,
    head: oneshot::Sender<ResponseHead>,
    out: mpsc::Sender<Bytes>,
}

struct ResponseHead {
    status: u16,
    headers: HeaderMap,
}

impl Job {
    /// A request with no client, for the request that runs a worker script and
    /// between a worker's requests. Its output goes nowhere.
    fn detached(public_dir: PathBuf) -> Job {
        let (_, body) = mpsc::channel(1);
        let (head, _) = oneshot::channel();
        let (out, _) = mpsc::channel(1);
        Job {
            extra: Vec::new(),
            method: Method::GET,
            uri: http::Uri::from_static("/"),
            version: Version::HTTP_11,
            headers: HeaderMap::new(),
            remote: None,
            public_dir,
            body,
            head,
            out,
        }
    }
}

/// Makes an exchange the current request on this PHP thread: SG(server_context)
/// points at it, and SG(request_info) into its strings.
unsafe fn point_globals(exchange: *mut Exchange) {
    unsafe {
        let globals = &mut *ext_php_rs_sapi_globals();
        globals.server_context = exchange.cast();
        let exchange = &*exchange;
        let info = &mut globals.request_info;
        info.request_method = exchange.c_method.as_ptr();
        info.query_string = exchange.c_query.as_ptr().cast_mut();
        info.request_uri = exchange.c_uri.as_ptr().cast_mut();
        info.path_translated = exchange.c_script.as_ptr().cast_mut();
        info.content_type = exchange.c_content_type.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        info.content_length = exchange.content_length;
        info.proto_num = exchange.proto_num;
    }
}

unsafe fn clear_globals() {
    unsafe {
        let globals = &mut *ext_php_rs_sapi_globals();
        globals.server_context = ptr::null_mut();
        let info = &mut globals.request_info;
        info.request_method = ptr::null();
        info.query_string = ptr::null_mut();
        info.request_uri = ptr::null_mut();
        info.path_translated = ptr::null_mut();
        info.content_type = ptr::null();
    }
}

/// Runs one request from a fresh PHP request on this PHP thread.
fn run_classic(script: &Path, job: Job) {
    let mut exchange = Exchange::new(job, script);
    env::reset();
    unsafe {
        point_globals(&raw mut exchange);
        let globals = &mut *ext_php_rs_sapi_globals();

        if php_request_startup() == ZEND_RESULT_CODE_SUCCESS {
            if let Err(error) = Embed::run_script(script) {
                tracing::debug!(target: "php", ?error, "script ended early");
            }
            if globals.headers_sent == 0 {
                sapi_send_headers();
            }
            php_request_shutdown(ptr::null_mut());
        } else {
            exchange.status = 500;
        }
        exchange.send_head();
        clear_globals();
    }
}

/// One request's state while PHP runs it; `SG(server_context)` points here.
struct Exchange {
    extra: Vec<(String, String)>,
    job_headers: HeaderMap,
    method: Method,
    uri: http::Uri,
    version: Version,
    remote: Option<SocketAddr>,
    public_dir: String,
    script: String,
    body: mpsc::Receiver<Bytes>,
    pending: Bytes,
    head: Option<oneshot::Sender<ResponseHead>>,
    out: mpsc::Sender<Bytes>,
    status: i32,
    response_headers: HeaderMap,
    content_length: i64,
    proto_num: c_int,
    // C strings that SG(request_info) points into while PHP runs.
    c_method: CString,
    c_query: CString,
    c_uri: CString,
    c_script: CString,
    c_content_type: Option<CString>,
    c_cookies: Option<CString>,
    /// Added to `$_SERVER` last, such as a worker's variables.
    vars: std::sync::Arc<[(String, String)]>,
}

impl Exchange {
    fn new(job: Job, script: &Path) -> Self {
        let c = |s: &str| CString::new(s.replace('\0', "")).unwrap();
        let header = |name: &HeaderName| job.headers.get(name).and_then(|v| v.to_str().ok());
        let cookies = job
            .headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join("; ");
        let script = script.to_string_lossy().into_owned();
        Exchange {
            c_method: c(job.method.as_str()),
            c_query: c(job.uri.query().unwrap_or("")),
            c_uri: c(job.uri.path_and_query().map_or("/", |p| p.as_str())),
            c_script: c(&script),
            c_content_type: header(&header::CONTENT_TYPE).map(c),
            c_cookies: (!cookies.is_empty()).then(|| c(&cookies)),
            content_length: header(&header::CONTENT_LENGTH)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            proto_num: match job.version {
                Version::HTTP_10 => 1000,
                Version::HTTP_2 => 2000,
                Version::HTTP_3 => 3000,
                _ => 1100,
            },
            public_dir: job.public_dir.to_string_lossy().into_owned(),
            script,
            job_headers: job.headers,
            extra: job.extra,
            method: job.method,
            uri: job.uri,
            version: job.version,
            remote: job.remote,
            body: job.body,
            pending: Bytes::new(),
            head: Some(job.head),
            out: job.out,
            status: 200,
            response_headers: HeaderMap::new(),
            vars: std::sync::Arc::new([]),
        }
    }

    fn with_vars(mut self, vars: std::sync::Arc<[(String, String)]>) -> Self {
        self.vars = vars;
        self
    }

    /// Hands the status and headers to the server; the body follows.
    fn send_head(&mut self) {
        if let Some(head) = self.head.take() {
            let status = u16::try_from(self.status).ok().filter(|s| *s >= 100).unwrap_or(200);
            let _ = head.send(ResponseHead {
                status,
                headers: std::mem::take(&mut self.response_headers),
            });
        }
    }

    fn register(&self, vars: &mut ServerVarRegistrar) {
        // The process environment first, as FrankenPHP does, so request variables win.
        for (name, value) in std::env::vars() {
            vars.register(&name, &value);
        }

        let host = self
            .job_headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or(self.uri.host())
            .unwrap_or("localhost");
        let (server_name, server_port) = match host.rsplit_once(':') {
            Some((name, port)) if !name.ends_with(']') || host.starts_with('[') => (name, port),
            _ => (host, "80"),
        };
        let protocol = match self.version {
            Version::HTTP_10 => "HTTP/1.0",
            Version::HTTP_2 => "HTTP/2.0",
            Version::HTTP_3 => "HTTP/3.0",
            _ => "HTTP/1.1",
        };

        vars.register("SERVER_SOFTWARE", "php-sapi");
        vars.register("GATEWAY_INTERFACE", "CGI/1.1");
        vars.register("SERVER_PROTOCOL", protocol);
        vars.register("SERVER_NAME", server_name);
        vars.register("SERVER_PORT", server_port);
        vars.register("REQUEST_SCHEME", "http");
        vars.register("REQUEST_METHOD", self.method.as_str());
        vars.register("REQUEST_URI", self.uri.path_and_query().map_or("/", |p| p.as_str()));
        vars.register("QUERY_STRING", self.uri.query().unwrap_or(""));
        vars.register("DOCUMENT_ROOT", &self.public_dir);
        vars.register("SCRIPT_FILENAME", &self.script);
        let script_name = format!(
            "/{}",
            Path::new(&self.script)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        );
        vars.register("SCRIPT_NAME", &script_name);
        vars.register("PHP_SELF", &script_name);
        if let Some(remote) = self.remote {
            vars.register("REMOTE_ADDR", &remote.ip().to_string());
            vars.register("REMOTE_PORT", &remote.port().to_string());
        }

        for (name, value) in &self.job_headers {
            let Ok(value) = value.to_str() else { continue };
            match *name {
                header::CONTENT_TYPE => vars.register("CONTENT_TYPE", value),
                header::CONTENT_LENGTH => vars.register("CONTENT_LENGTH", value),
                // httpoxy: never let a request set HTTP_PROXY.
                _ if name.as_str() == "proxy" => {}
                _ => vars.register(
                    &format!("HTTP_{}", name.as_str().to_ascii_uppercase().replace('-', "_")),
                    value,
                ),
            }
        }
        for (name, value) in self.vars.iter().chain(&self.extra) {
            vars.register(name, value);
        }
    }
}

impl ServerContext for Exchange {
    fn init_request_info(&self, _info: &mut RequestInfo) {}

    fn read_post(&mut self, buf: &mut [u8]) -> usize {
        while self.pending.is_empty() {
            match self.body.blocking_recv() {
                Some(chunk) => self.pending = chunk,
                None => return 0,
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.advance(n);
        n
    }

    fn read_cookies(&self) -> Option<&str> {
        self.c_cookies.as_ref().and_then(|c| c.to_str().ok())
    }

    fn finish_request(&mut self) -> bool {
        let unfinished = self.head.is_some();
        self.send_head();
        unfinished
    }

    fn is_request_finished(&self) -> bool {
        self.head.is_none()
    }
}

/// The SAPI: PHP's callbacks into the server.
struct Server;

impl Sapi for Server {
    type Context = Exchange;

    fn name() -> &'static str {
        "php-sapi"
    }

    fn pretty_name() -> &'static str {
        "php-sapi (FrankenPHP for Rust)"
    }

    fn ub_write(exchange: &mut Exchange, buf: &[u8]) -> usize {
        exchange.send_head();
        // A client that went away doesn't stop the script, as with php-fpm.
        let _ = exchange.out.blocking_send(Bytes::copy_from_slice(buf));
        buf.len()
    }

    fn flush(exchange: &mut Exchange) {
        exchange.send_head();
    }

    fn log_message(message: &str, _syslog_type: i32) {
        tracing::warn!(target: "php", "{message}");
    }

    fn send_headers(exchange: &mut Exchange, headers: &SapiHeaders) -> SendHeadersResult {
        exchange.status = headers.http_response_code();
        SendHeadersResult::DoSend
    }

    fn send_header(exchange: &mut Exchange, header: &SapiHeader) {
        if let Some((name, value)) = header.as_name_value()
            && let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value))
        {
            exchange.response_headers.append(name, value);
        }
    }

    fn register_server_variables(exchange: &mut Exchange, vars: &mut ServerVarRegistrar) {
        exchange.register(vars);
    }
}

/// Replaces ext-php-rs's cookie callback, which leaks a copy of the cookie
/// header on every request. PHP copies the string; the exchange owns it.
unsafe extern "C" fn read_cookies() -> *mut c_char {
    let context = unsafe { (*ext_php_rs_sapi_globals()).server_context }.cast::<Exchange>();
    if context.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        (*context)
            .c_cookies
            .as_ref()
            .map_or(ptr::null_mut(), |c| c.as_ptr().cast_mut())
    }
}

/// Runs a PHP script as PHP's CLI would, with `args` as its `$argv` (the
/// script first), and returns its exit status. PHP reads php.ini from
/// `PHPRC`. Call it instead of [`Php::start`], at most once per process.
///
/// # Panics
///
/// Panics when PHP is already running in this process.
pub fn cli(executable: &str, args: &[String]) -> i32 {
    assert!(STARTED.set(()).is_ok(), "PHP is already running in this process");
    let mut owned: Vec<CString> = Vec::with_capacity(args.len() + 1);
    for arg in std::iter::once(executable).chain(args.iter().map(String::as_str)) {
        owned.push(CString::new(arg.replace('\0', "")).unwrap());
    }
    let mut argv: Vec<*mut c_char> = owned.iter().map(|arg| arg.as_ptr().cast_mut()).collect();
    argv.push(ptr::null_mut());
    unsafe { php_sapi_cli(c_int::try_from(owned.len()).unwrap_or(c_int::MAX), argv.as_mut_ptr()) }
}
