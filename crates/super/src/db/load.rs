//! `super db load` (Go's `cmd/super/db/load`): read files or standard
//! input and commit their values to a branch.
//!
//! The load is one commit: its data objects are written first and the
//! commit object last, so a load that SIGINT or SIGTERM interrupts (or
//! that fails) leaves no commit, and its objects are deleted (see
//! `superdb_db::branch`).  Go's progress display on a terminal isn't
//! ported (port/DIVERGENCES.md).

use std::sync::Arc;

use superdb_runtime::context::Context;
use superdb_runtime::exec::Environment;
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::Any;

use super::cmds::{Sub, sub_spec};
use super::flags::{CommitFlags, ERR_NO_HEAD, TableFlags};
use super::{Db, new_context, say};
use crate::charm::{Error, Spec};
use crate::cli::{inputflags, runtimeflags};
use crate::goflag::FlagSet;

pub fn spec() -> Spec {
    sub_spec::<Load>(
        "load",
        "load [options] file|S3-object|- ...",
        "add and commit data to a branch",
        "\nSee https://superdb.org/command/db.html#super-db-load\n",
    )
}

struct Load {
    commit: CommitFlags,
    input: inputflags::Flags,
    table: TableFlags,
    runtime: runtimeflags::Flags,
}

impl Sub for Load {
    fn new(fs: &mut FlagSet) -> Load {
        let mut commit = CommitFlags::default();
        commit.set_flags(fs);
        let mut input = inputflags::Flags::default();
        input.set_flags(fs);
        let mut table = TableFlags::default();
        table.set_flags(fs);
        let mut runtime = runtimeflags::Flags::default();
        runtime.set_flags(fs);
        Load {
            commit,
            input,
            table,
            runtime,
        }
    }

    fn run(&self, d: &Db, args: &[String]) -> Result<(), Error> {
        d.init(&[&|| self.input.init(), &|| self.runtime.init()])?;
        if args.is_empty() {
            return Err(
                "super db load: at least one input file must be specified (- for stdin)".into(),
            );
        }
        let db = d.flags.open()?;
        let ctx = new_context();
        let readers = self.open(&ctx, args);
        let head = self.table.head()?;
        if head.table.is_empty() {
            return Err(ERR_NO_HEAD.into());
        }
        let table = db
            .table_id(&ctx, &head.table)
            .map_err(|e| Error::Msg(e.to_string()))?;
        let mut input = Concat { readers, next: 0 };
        let commit = db
            .load(
                &ctx,
                table,
                &head.branch,
                &mut input,
                &self.commit.commit_message(),
            )
            .map_err(|e| Error::Msg(e.to_string()))?;
        say(d.flags.quiet(), format!("{commit} committed"));
        Ok(())
    }
}

impl Load {
    /// Go's `open`: a reader for each path ("-" is standard input).  A
    /// path that can't be opened is reported and skipped.
    fn open(&self, ctx: &Arc<Context>, paths: &[String]) -> Vec<BoxPuller> {
        let mut env = Environment::new();
        env.reader_opts = self.input.reader_opts();
        if env.reader_opts.format.is_empty() {
            env.reader_opts.format = "auto".into();
        }
        env.stream_stdin = true;
        let mut readers = Vec::new();
        for path in paths {
            let path = if path == "-" { "stdio:stdin" } else { path };
            match env.open_unprefixed(ctx, path, "") {
                Ok(r) => readers.push(r),
                Err(e) => eprintln!("{path}: {e}"),
            }
        }
        readers
    }
}

/// Go's `vio.ConcatPuller`: the readers' values, one after another.
struct Concat {
    readers: Vec<BoxPuller>,
    next: usize,
}

impl Puller for Concat {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        while let Some(r) = self.readers.get_mut(self.next) {
            if done {
                // Stop the reader and every one after it.
                let _ = r.pull(true);
                self.next += 1;
                continue;
            }
            match r.pull(false)? {
                Some(v) => return Ok(Some(v)),
                None => self.next += 1,
            }
        }
        Ok(None)
    }
}
