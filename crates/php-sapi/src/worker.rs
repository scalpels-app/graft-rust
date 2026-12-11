//! Worker mode: PHP threads that each run a long-running script, which takes
//! requests one at a time with `frankenphp_handle_request()` (src/sapi.c).
//!
//! The script itself runs inside a request with no client. When it asks for a
//! request, that request ends and the next client's begins; between requests,
//! and after the last one, a client-less request is current again, so output
//! outside a request goes nowhere.

use std::cell::{Cell, RefCell};
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{io, ptr, thread};

use ext_php_rs::embed::{Embed, PhpThreadGuard};
use ext_php_rs::ffi::{ZEND_RESULT_CODE_SUCCESS, php_request_shutdown, php_request_startup};

use crate::{Exchange, Job, WorkerConfig, clear_globals, env, point_globals};

unsafe extern "C" {
    fn php_sapi_worker_started();
}

/// What a worker thread needs to take its next request.
struct Worker {
    queue: crossbeam_channel::Receiver<Job>,
    /// The front controller, which `$_SERVER` names as the script.
    front: PathBuf,
    public_dir: PathBuf,
    vars: Arc<[(String, String)]>,
}

impl Worker {
    fn detached(&self, script: &Path) -> Box<Exchange> {
        Box::new(Exchange::new(Job::detached(self.public_dir.clone()), script).with_vars(self.vars.clone()))
    }
}

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    /// The current request; SG(server_context) points into it.
    static CURRENT: RefCell<Option<Box<Exchange>>> = const { RefCell::new(None) };
    static STOPPED: Cell<bool> = const { Cell::new(false) };
    static SERVED: Cell<u64> = const { Cell::new(0) };
}

/// Starts the worker threads and returns the queue that feeds them.
pub(crate) fn start(
    config: WorkerConfig,
    front: &Path,
    public_dir: &Path,
) -> io::Result<crossbeam_channel::Sender<Job>> {
    let script = config.script.canonicalize()?;
    let mut vars = config.env;
    vars.push(("FRANKENPHP_WORKER".into(), "1".into()));
    let vars: Arc<[(String, String)]> = vars.into();

    let (jobs, queue) = crossbeam_channel::unbounded::<Job>();
    for n in 0..config.threads.max(1) {
        let worker = Worker {
            queue: queue.clone(),
            front: front.to_owned(),
            public_dir: public_dir.to_owned(),
            vars: vars.clone(),
        };
        let script = script.clone();
        thread::Builder::new().name(format!("php-worker-{n}")).spawn(move || {
            let _php = PhpThreadGuard::new();
            run(worker, &script);
        })?;
    }
    Ok(jobs)
}

/// Runs the worker script until the queue closes, starting it again whenever it ends.
fn run(worker: Worker, script: &Path) {
    let first = worker.detached(script);
    WORKER.set(Some(worker));
    let mut exchange = Some(first);
    while !STOPPED.get() {
        let current = exchange
            .take()
            .unwrap_or_else(|| WORKER.with_borrow(|w| w.as_ref().unwrap().detached(script)));
        install(current);
        env::reset();
        SERVED.set(0);
        unsafe {
            if php_request_startup() == ZEND_RESULT_CODE_SUCCESS {
                php_sapi_worker_started();
                if let Err(error) = Embed::run_script(script) {
                    tracing::debug!(target: "php", ?error, "worker script ended early");
                }
                php_request_shutdown(ptr::null_mut());
            }
            clear_globals();
        }
        CURRENT.take();
        if !STOPPED.get() && SERVED.get() == 0 {
            // A script that ends before serving anything would otherwise restart in a tight loop.
            tracing::error!(target: "php", "the worker script {} stopped without serving a request", script.display());
            thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Makes `exchange` the current request, then drops the one it replaces.
fn install(mut exchange: Box<Exchange>) {
    unsafe { point_globals(&raw mut *exchange) };
    drop(CURRENT.replace(Some(exchange)));
}

#[unsafe(no_mangle)]
extern "C" fn php_sapi_is_worker() -> c_int {
    WORKER.with_borrow(|worker| c_int::from(worker.is_some()))
}

/// Waits for the next request and makes it current: 1, or 0 when the queue
/// closed and the worker should stop.
#[unsafe(no_mangle)]
extern "C" fn php_sapi_worker_next() -> c_int {
    let Some((queue, front, vars, public_dir)) = WORKER.with_borrow(|worker| {
        worker
            .as_ref()
            .map(|w| (w.queue.clone(), w.front.clone(), w.vars.clone(), w.public_dir.clone()))
    }) else {
        return 0;
    };
    match queue.recv() {
        Ok(job) => {
            install(Box::new(Exchange::new(job, &front).with_vars(vars)));
            env::reset();
            SERVED.set(SERVED.get() + 1);
            1
        }
        Err(_) => {
            STOPPED.set(true);
            install(Box::new(
                Exchange::new(Job::detached(public_dir), &front).with_vars(vars),
            ));
            0
        }
    }
}

/// Ends the current request: sends its status and headers if no body did,
/// and closes its body by replacing it with a client-less request.
#[unsafe(no_mangle)]
extern "C" fn php_sapi_worker_finish() {
    CURRENT.with_borrow_mut(|current| {
        if let Some(exchange) = current {
            exchange.send_head();
        }
    });
    let detached = WORKER.with_borrow(|worker| worker.as_ref().map(|w| w.detached(&w.front)));
    if let Some(detached) = detached {
        install(detached);
    }
}
