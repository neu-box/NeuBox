use std::io::{self, Write};
use std::sync::{Arc, Mutex};

enum SinkInner {
    Stderr,
    Buffer(Vec<u8>),
    Discard,
}

/// A cloneable writer used for logs and for streaming a handler's stderr.
#[derive(Clone)]
pub struct OutputSink {
    inner: Arc<Mutex<SinkInner>>,
}

impl OutputSink {
    pub fn stderr() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SinkInner::Stderr)),
        }
    }

    pub fn buffer() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SinkInner::Buffer(Vec::new()))),
        }
    }

    pub fn discard() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SinkInner::Discard)),
        }
    }

    pub fn contents(&self) -> Vec<u8> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            SinkInner::Buffer(buffer) => buffer.clone(),
            _ => Vec::new(),
        }
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.contents()).into_owned()
    }

    pub fn buffer_hint(&self) -> Option<Vec<u8>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            SinkInner::Buffer(buffer) => Some(buffer.clone()),
            _ => None,
        }
    }
}

impl Write for OutputSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            SinkInner::Stderr => {
                let mut stderr = io::stderr().lock();
                stderr.write(buf)
            }
            SinkInner::Buffer(buffer) => {
                buffer.extend_from_slice(buf);
                Ok(buf.len())
            }
            SinkInner::Discard => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            SinkInner::Stderr => io::stderr().lock().flush(),
            _ => Ok(()),
        }
    }
}
