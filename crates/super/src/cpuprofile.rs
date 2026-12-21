//! `-cpuprofile`: a pprof CPU profile of the command, as Go's
//! `pprof.StartCPUProfile` writes, so `go tool pprof` (and anything
//! else that reads Go's profiles) reads it too.  The profiler samples
//! every thread's stack 100 times a second, Go's rate, from a SIGPROF
//! handler.  It's built only with the `cpuprofile` feature; without it,
//! the flag is accepted and ignored (see port/DIVERGENCES.md).

#[cfg(feature = "cpuprofile")]
mod imp {
    use std::sync::Mutex;

    use pprof::protos::Message;

    /// The running profiler and the file its profile goes to.
    static PROFILE: Mutex<Option<(pprof::ProfilerGuard<'static>, String)>> = Mutex::new(None);

    pub fn start(path: &str) -> Result<(), String> {
        // Create the file now, as Go does, so a bad path fails before
        // the query runs instead of after.
        std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(100)
            // Unwinding a stack while it's in these libraries can
            // deadlock (e.g., on the dynamic loader's lock), so samples
            // that land in them are dropped, as pprof-rs advises.
            .blocklist(&["libc", "libgcc", "pthread", "vdso"])
            .build()
            .map_err(|e| format!("cpuprofile: {e}"))?;
        *PROFILE.lock().unwrap() = Some((guard, path.to_string()));
        Ok(())
    }

    pub fn finish() {
        let Some((guard, path)) = PROFILE.lock().unwrap().take() else {
            return;
        };
        let res = guard
            .report()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|report| report.pprof().map_err(|e| e.to_string()))
            .and_then(|profile| {
                let mut buf = Vec::new();
                profile.encode(&mut buf).map_err(|e| e.to_string())?;
                std::fs::write(&path, buf).map_err(|e| e.to_string())
            });
        if let Err(e) = res {
            eprintln!("cpuprofile: {path}: {e}");
        }
    }
}

#[cfg(not(feature = "cpuprofile"))]
mod imp {
    pub fn start(_path: &str) -> Result<(), String> {
        Ok(())
    }

    pub fn finish() {}
}

/// Starts profiling into `path` (no-op if empty).
pub fn start(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    imp::start(path)
}

/// Stops profiling, if it was started, and writes the profile.
pub fn finish() {
    imp::finish()
}
