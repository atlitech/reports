use std::process::ExitCode;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "jemalloc", not(feature = "mimalloc")))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> ExitCode {
    // Before anything else. Chrome's processes run as the same user, and without this one that a
    // document took over could read this process's memory and environment: other callers' documents,
    // and the credentials in its settings. It also means no core dumps, and a debugger or profiler
    // needs CAP_SYS_PTRACE.
    #[cfg(target_os = "linux")]
    if let Err(error) =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        eprintln!("The server could not start: its memory cannot be protected: {error}");
        return ExitCode::FAILURE;
    }
    serve()
}

#[tokio::main]
async fn serve() -> ExitCode {
    match reports_server::run(std::env::args().skip(1).collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("The server could not start: {error}");
            ExitCode::FAILURE
        }
    }
}
