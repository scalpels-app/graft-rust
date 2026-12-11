use std::process::ExitCode;

// mimalloc handles a server's many small, short-lived allocations across threads faster than the system allocator...
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    // Shares settings with the PHP app, and runs `app artisan …` with the embedded PHP.
    if let Some(code) = graft::boot() {
        return code;
    }
    app::configure().run()
}
