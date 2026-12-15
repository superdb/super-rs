//! The `super` command: a port of Go's `cmd/super` and `cli` packages.
//!
//! `super` runs a SuperSQL query over files or standard input, compiled
//! by superdb-compiler and run on superdb-runtime, reading and writing
//! with superdb-sio.  Its flags, help, error messages and exit codes are
//! Go's: flags parse with a port of Go's `flag` package ([`goflag`]) and
//! commands are dispatched with a port of Go's `pkg/charm` ([`charm`]).
//! `super db` is a stub until the database is ported (P4).

mod charm;
mod cli;
mod compile;
mod db;
mod dev;
mod devbsup;
mod emitter;
mod goerr;
mod goflag;
mod query;
mod root;
mod signals;
mod terminal;
mod typer;

/// The error for something Go's `super` does that the port can't yet.
pub fn unsupported(what: &str) -> String {
    format!("not yet supported by the Rust port: {what}")
}

/// The stack of the thread that runs the command.  The compiler and
/// runtime recurse on a query's structure (e.g., building and dropping a
/// deeply nested DAG), so they get a large stack, as xtask's runner
/// gives them (address space, not memory, until it's used).
const STACK_SIZE: usize = 512 << 20;

fn main() {
    // Go ignores SIGPIPE's default action and exits quietly when a write
    // to a closed pipe fails; Rust ignores SIGPIPE, so a failed write
    // returns an error, which super reports.  Restore the default so
    // `super ... | head` ends as Go's does, killed by SIGPIPE.
    // SAFETY: setting a signal's disposition to its default is
    // async-signal-safe and done before any other thread starts.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = std::thread::Builder::new()
        .name("super".into())
        .stack_size(STACK_SIZE)
        .spawn(move || root::spec().exec(&args))
        .expect("can start the main thread")
        .join();
    match res {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
        // The panic's message was printed by the panic hook.
        Err(_) => std::process::exit(2),
    }
}
