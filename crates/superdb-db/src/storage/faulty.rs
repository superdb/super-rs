//! An engine that wraps another and injects faults, for tests.

use std::sync::Arc;

use super::{Engine, Info, Reader, Uri, Writer};
use crate::error::{Error, ErrorKind, Result};

type PutHook = dyn Fn(&dyn Engine, &Uri, &[u8]) -> Option<Result<()>> + Send + Sync;
type GetHook = dyn Fn(&Uri) -> Option<Error> + Send + Sync;

/// An engine that passes calls to `inner`, except the put-if-not-exists
/// calls its put hook answers and the gets its get hook fails.
pub(crate) struct Faulty {
    inner: Arc<dyn Engine>,
    put: Box<PutHook>,
    get: Box<GetHook>,
}

impl Faulty {
    pub(crate) fn new(
        inner: Arc<dyn Engine>,
        put: impl Fn(&dyn Engine, &Uri, &[u8]) -> Option<Result<()>> + Send + Sync + 'static,
    ) -> Faulty {
        Faulty {
            inner,
            put: Box::new(put),
            get: Box::new(|_| None),
        }
    }

    /// An engine whose put-if-not-exists calls for URIs `lose` picks
    /// write the object and then fail with [`ErrorKind::Exists`], as the
    /// S3 client's retry of a put whose response was lost does.
    pub(crate) fn losing(
        inner: Arc<dyn Engine>,
        lose: impl Fn(&Uri) -> bool + Send + Sync + 'static,
    ) -> Faulty {
        Faulty::new(inner, move |e, uri, data| {
            lose(uri).then(|| {
                e.put_if_not_exists(uri, data)?;
                Err(exists(uri))
            })
        })
    }

    /// Fails the gets `f` picks.
    pub(crate) fn failing_gets(
        mut self,
        f: impl Fn(&Uri) -> Option<Error> + Send + Sync + 'static,
    ) -> Faulty {
        self.get = Box::new(f);
        self
    }
}

pub(crate) fn exists(uri: &Uri) -> Error {
    Error::new(
        ErrorKind::Exists,
        format!("{uri}: At least one of the pre-conditions you specified did not hold"),
    )
}

impl Engine for Faulty {
    fn get(&self, uri: &Uri) -> Result<Box<dyn Reader>> {
        if let Some(e) = (self.get)(uri) {
            return Err(e);
        }
        self.inner.get(uri)
    }
    fn put(&self, uri: &Uri) -> Result<Box<dyn Writer>> {
        self.inner.put(uri)
    }
    fn put_if_not_exists(&self, uri: &Uri, data: &[u8]) -> Result<()> {
        match (self.put)(&*self.inner, uri, data) {
            Some(r) => r,
            None => self.inner.put_if_not_exists(uri, data),
        }
    }
    fn delete(&self, uri: &Uri) -> Result<()> {
        self.inner.delete(uri)
    }
    fn delete_by_prefix(&self, uri: &Uri) -> Result<()> {
        self.inner.delete_by_prefix(uri)
    }
    fn exists(&self, uri: &Uri) -> Result<bool> {
        self.inner.exists(uri)
    }
    fn size(&self, uri: &Uri) -> Result<u64> {
        self.inner.size(uri)
    }
    fn list(&self, uri: &Uri) -> Result<Vec<Info>> {
        self.inner.list(uri)
    }
}
