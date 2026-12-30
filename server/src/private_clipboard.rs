//! Process-private clipboard bridge.
//!
//! On the Chromium backend, [`PrivateClipboard::load`] calls into the patched CEF runtime's in-memory clipboard.
//! On the Sanderling backend, [`PrivateClipboard::in_memory`] shares an in-process [`InMemoryClipboard`] directly
//! with Servo's `ClipboardDelegate`. Neither path ever touches the host OS clipboard.

use std::ffi::{CString, c_char, c_int};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;

use crate::clipboard::{MAX_BYTES, Snapshot};
use crate::patched_runtime::Library;

/// Command-line switch that makes the patched runtime install its in-memory clipboard.
#[cfg_attr(not(feature = "chromium"), expect(dead_code, reason = "CEF command-line switch"))]
pub const SWITCH: &str = "isolated-clipboard";

const TEXT: c_int = 0;
const HTML: c_int = 1;
const PNG: c_int = 2;
const ABSENT: i64 = -1;

type Enabled = unsafe extern "C" fn() -> c_int;
type Generation = unsafe extern "C" fn() -> i64;
type Read = unsafe extern "C" fn(c_int, *mut u8, usize) -> i64;
type Write =
    unsafe extern "C" fn(*const u8, usize, *const u8, usize, *const u8, usize, *const *const c_char, usize) -> c_int;

#[derive(Default)]
struct InMemoryState {
    generation: i64,
    snapshot: Snapshot,
}

/// Process-private in-memory clipboard shared between [`PrivateClipboard`] and an embedded Rust browser engine
/// (such as Sanderling's `ClipboardDelegate`) without touching the host OS clipboard.
#[derive(Clone, Default)]
pub struct InMemoryClipboard {
    state: Arc<Mutex<InMemoryState>>,
}

#[cfg_attr(not(feature = "sanderling"), expect(dead_code, reason = "used by the Sanderling backend"))]
impl InMemoryClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().expect("in-memory clipboard poisoned");
        state.snapshot = Snapshot::default();
        state.generation = state.generation.wrapping_add(1);
    }

    pub fn get_text(&self) -> String {
        let state = self.state.lock().expect("in-memory clipboard poisoned");
        state.snapshot.text.clone().unwrap_or_default()
    }

    pub fn set_text(&self, text: String) {
        let mut state = self.state.lock().expect("in-memory clipboard poisoned");
        state.snapshot = Snapshot {
            text: Some(text),
            ..Snapshot::default()
        }
        .bounded();
        state.generation = state.generation.wrapping_add(1);
    }
}

enum Backend {
    Cef {
        generation: Generation,
        read: Read,
        write: Write,
    },
    InMemory(InMemoryClipboard),
}

pub struct PrivateClipboard {
    backend: Backend,
    /// Generation of the last snapshot read or written here.
    seen: i64,
}

impl PrivateClipboard {
    /// Creates a process-private clipboard backed by an in-memory [`InMemoryClipboard`].
    pub fn in_memory(shared: InMemoryClipboard) -> Self {
        let seen = shared.state.lock().expect("in-memory clipboard poisoned").generation;
        Self {
            backend: Backend::InMemory(shared),
            seen,
        }
    }

    /// Resolves the patched runtime's exports and checks the private clipboard is installed.
    ///
    /// The returned functions stay valid while the CEF runtime remains loaded.
    pub fn load() -> anyhow::Result<Self> {
        let library = Library::open()?;
        // UNTESTED: The item-write export must differ from older write exports so incompatible ABIs fail at startup.
        // Recheck the export name and signature in isolated-clipboard.patch when changing this binding.
        // SAFETY: Each name is resolved to the signature the patched runtime declares for it.
        let (enabled, generation, read, write) = unsafe {
            (
                library.symbol::<Enabled>(c"cef_isolated_clipboard_enabled")?,
                library.symbol::<Generation>(c"cef_isolated_clipboard_generation")?,
                library.symbol::<Read>(c"cef_isolated_clipboard_read")?,
                library.symbol::<Write>(c"cef_isolated_clipboard_write_item")?,
            )
        };
        // SAFETY: The caller runs on the CEF UI thread after initialization.
        anyhow::ensure!(
            unsafe { enabled() } == 1,
            "the CEF runtime did not install its private clipboard"
        );
        let mut clipboard = Self {
            backend: Backend::Cef {
                generation,
                read,
                write,
            },
            seen: 0,
        };
        clipboard.seen = clipboard.current_generation()?;
        Ok(clipboard)
    }

    fn current_generation(&self) -> anyhow::Result<i64> {
        match &self.backend {
            Backend::Cef { generation, .. } => {
                // SAFETY: The function takes no arguments and runs on the CEF UI thread.
                let gen_val = unsafe { generation() };
                anyhow::ensure!(0 <= gen_val, "private clipboard generation failed with {gen_val}");
                Ok(gen_val)
            }
            Backend::InMemory(shared) => Ok(shared.state.lock().expect("in-memory clipboard poisoned").generation),
        }
    }

    /// Returns the browser's clipboard if a page changed it since the last call or write.
    pub fn take_change(&mut self) -> anyhow::Result<Option<Snapshot>> {
        let generation = self.current_generation()?;
        if generation == self.seen {
            return Ok(None);
        }
        self.seen = generation;
        match &self.backend {
            Backend::Cef { .. } => {
                let snapshot = Snapshot {
                    text: self
                        .read_kind(TEXT)?
                        .map(String::from_utf8)
                        .transpose()
                        .context("private clipboard text is not valid UTF-8")?,
                    html: self
                        .read_kind(HTML)?
                        .map(String::from_utf8)
                        .transpose()
                        .context("private clipboard HTML is not valid UTF-8")?,
                    png: self.read_kind(PNG)?,
                };
                Ok(Some(snapshot))
            }
            Backend::InMemory(shared) => {
                let state = shared.state.lock().expect("in-memory clipboard poisoned");
                Ok(Some(state.snapshot.clone()))
            }
        }
    }

    /// The text on the browser's clipboard, such as the client's after redirection.
    pub fn text(&self) -> anyhow::Result<Option<String>> {
        match &self.backend {
            Backend::Cef { .. } => self
                .read_kind(TEXT)?
                .map(String::from_utf8)
                .transpose()
                .context("private clipboard text is not valid UTF-8"),
            Backend::InMemory(shared) => Ok(shared
                .state
                .lock()
                .expect("in-memory clipboard poisoned")
                .snapshot
                .text
                .clone()),
        }
    }

    fn read_kind(&self, kind: c_int) -> anyhow::Result<Option<Vec<u8>>> {
        let Backend::Cef { read, .. } = &self.backend else {
            return Ok(None);
        };
        // SAFETY: A null buffer with zero capacity only queries the length.
        let length = unsafe { read(kind, std::ptr::null_mut(), 0) };
        if length == ABSENT {
            return Ok(None);
        }
        let length =
            usize::try_from(length).map_err(|_| anyhow::anyhow!("private clipboard read failed with {length}"))?;
        if MAX_BYTES < length {
            tracing::debug!(kind, length, "Ignored oversized browser clipboard representation");
            return Ok(None);
        }
        let mut bytes = vec![0; length];
        // SAFETY: The buffer is writable for `length` bytes.
        let copied = unsafe { read(kind, bytes.as_mut_ptr(), bytes.len()) };
        // The clipboard cannot change between the two calls because both run on the UI thread.
        anyhow::ensure!(
            usize::try_from(copied) == Ok(length),
            "private clipboard changed during a read"
        );
        Ok(Some(bytes))
    }

    /// Replaces the browser's clipboard with client content and files.
    pub fn write(&mut self, snapshot: &Snapshot, files: &[&Path]) -> anyhow::Result<()> {
        match &self.backend {
            Backend::InMemory(shared) => {
                let mut state = shared.state.lock().expect("in-memory clipboard poisoned");
                state.snapshot = snapshot.clone().bounded();
                state.generation = state.generation.wrapping_add(1);
                self.seen = state.generation;
                Ok(())
            }
            Backend::Cef { write, .. } => {
                fn parts(bytes: Option<&[u8]>) -> (*const u8, usize) {
                    bytes.map_or((std::ptr::null(), 0), |bytes| (bytes.as_ptr(), bytes.len()))
                }
                let (text, text_length) = parts(snapshot.text.as_deref().map(str::as_bytes));
                let (html, html_length) = parts(snapshot.html.as_deref().map(str::as_bytes));
                let (png, png_length) = parts(snapshot.png.as_deref());
                let paths = files
                    .iter()
                    .map(|path| {
                        let path = path.to_str().context("clipboard file path is not UTF-8")?;
                        Ok(CString::new(path)?)
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let pointers: Vec<_> = paths.iter().map(|path| path.as_ptr()).collect();
                let file_pointer = if pointers.is_empty() {
                    std::ptr::null()
                } else {
                    pointers.as_ptr()
                };
                // SAFETY: Non-null buffers are readable for their lengths and file pointers are NUL-terminated.
                let status = unsafe {
                    write(
                        text,
                        text_length,
                        html,
                        html_length,
                        png,
                        png_length,
                        file_pointer,
                        pointers.len(),
                    )
                };
                anyhow::ensure!(status == 0, "private clipboard write failed with {status}");
                self.seen = self.current_generation()?;
                Ok(())
            }
        }
    }
}
