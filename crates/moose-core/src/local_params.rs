//! Param stores the host never sees.
//!
//! A plugin's settings that are not automation targets (project settings,
//! per-user preferences) are still `#[derive(Params)]` structs: they get
//! ranges, defaults, value text and stable string ids for free. They are
//! never registered with the host, so they cost no host parameter slots,
//! never show in automation lanes and never move under host automation.
//!
//! - [`LocalParams`] holds one such store. As a `#[persist]` field of the
//!   host params struct it saves with the plugin state (project settings),
//!   so the normal schema migration chain covers it.
//! - [`crate::prefs::Prefs`] keeps one in a per-user file (preferences).
//! - [`LocalParams::bridge`] makes either bindable from editors: install it
//!   with [`crate::editor::PluginContext::with_bridge`] and bind controls
//!   exactly as for host params. Edits change the store, never the host.
//!
//! Text form (both the persist bytes and the prefs file): one
//! `string_id = plain value` line per param, in declaration order. Unknown
//! keys are skipped on load, so fields can be added, removed and reordered.
//! Values are the plain value (an enum's variant index); a value outside
//! the param's range is clamped by the store.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use moose_params::Params;

use crate::custom_state::{PersistField, StateCursor};
use crate::editor::EditorBridge;
use crate::events::TransportInfo;

/// A host-invisible param store. Cheap to clone: clones share the store.
pub struct LocalParams<P: Params> {
    inner: Arc<Inner<P>>,
}

struct Inner<P> {
    params: Arc<P>,
    /// Bumped on every change made through this handle.
    revision: AtomicU64,
}

impl<P: Params> Clone for LocalParams<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<P: Params + Default> Default for LocalParams<P> {
    fn default() -> Self {
        Self::new(P::new_arc())
    }
}

impl<P: Params> LocalParams<P> {
    #[must_use]
    pub fn new(params: Arc<P>) -> Self {
        Self {
            inner: Arc::new(Inner {
                params,
                revision: AtomicU64::new(0),
            }),
        }
    }

    /// The typed store, for reads (`params().field.value()`).
    #[must_use]
    pub fn params(&self) -> &Arc<P> {
        &self.inner.params
    }

    /// Changes made through this handle so far ([`Self::set_plain`],
    /// [`Self::set_normalized`], [`Self::load_text`], the bridge).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Acquire)
    }

    fn bump(&self) {
        self.inner.revision.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_plain(&self, id: u32, plain: f64) {
        self.inner.params.set_plain(id, plain);
        self.bump();
    }

    pub fn set_normalized(&self, id: u32, normalized: f64) {
        self.inner
            .params
            .set_normalized(id, normalized.clamp(0.0, 1.0));
        self.bump();
    }

    /// `(string id, plain value)` for every param, in declaration order.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, f64)> {
        let params = &self.inner.params;
        params
            .param_string_ids()
            .into_iter()
            .filter_map(|(id, key)| Some((key, params.get_plain(id)?)))
            .collect()
    }

    /// The text form: one `key = value` line per param.
    #[must_use]
    pub fn to_text(&self) -> String {
        write_text(&self.entries())
    }

    /// Apply the text form. Returns how many entries were applied; unknown
    /// keys and malformed lines are skipped.
    #[allow(
        clippy::must_use_candidate,
        reason = "the count is diagnostic; most callers only apply the text"
    )]
    pub fn load_text(&self, text: &str) -> usize {
        self.load(parse_text(text))
    }

    /// Apply plain values by string id; how many were known.
    pub(crate) fn load(&self, entries: impl IntoIterator<Item = (impl AsRef<str>, f64)>) -> usize {
        let params = &self.inner.params;
        let ids = params.param_string_ids();
        let mut applied = 0;
        for (key, value) in entries {
            if let Some((id, _)) = ids.iter().find(|(_, k)| k == key.as_ref()) {
                params.set_plain(*id, value);
                applied += 1;
            }
        }
        if applied > 0 {
            self.bump();
        }
        applied
    }

    /// An editor bridge over this store. Param reads and edits go to the
    /// store; `commit` runs once per finished gesture (`end_edit`), for
    /// example `host.mark_dirty()` for project settings or
    /// [`crate::prefs::Prefs::save`] for preferences. Resize, meters,
    /// custom state and transport still go to `host`.
    #[must_use]
    pub fn bridge(
        &self,
        host: Arc<dyn EditorBridge>,
        commit: impl Fn() + Send + Sync + 'static,
    ) -> Arc<dyn EditorBridge> {
        Arc::new(LocalBridge {
            store: self.clone(),
            host,
            commit: Box::new(commit),
        })
    }
}

/// Saves as its text form, behind a `u32` byte length.
impl<P: Params> PersistField for LocalParams<P> {
    fn persist_write(&self, buf: &mut Vec<u8>) {
        let text = self.to_text();
        let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&text.as_bytes()[..len as usize]);
    }

    fn persist_read(&self, cursor: &mut StateCursor) {
        let Some(len) = cursor.read_bytes(4) else {
            return;
        };
        let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
        if let Some(text) = cursor
            .read_bytes(len)
            .and_then(|b| std::str::from_utf8(b).ok())
        {
            self.load_text(text);
        }
    }
}

struct LocalBridge<P: Params> {
    store: LocalParams<P>,
    host: Arc<dyn EditorBridge>,
    commit: Box<dyn Fn() + Send + Sync>,
}

impl<P: Params> EditorBridge for LocalBridge<P> {
    fn begin_edit(&self, _id: u32) {}
    fn set_param(&self, id: u32, normalized: f64) {
        self.store.set_normalized(id, normalized);
    }
    fn end_edit(&self, _id: u32) {
        (self.commit)();
    }
    fn request_resize(&self, w: u32, h: u32) -> bool {
        self.host.request_resize(w, h)
    }
    fn get_param(&self, id: u32) -> f64 {
        self.store.params().get_normalized(id).unwrap_or(0.0)
    }
    fn get_param_plain(&self, id: u32) -> f64 {
        self.store.params().get_plain(id).unwrap_or(0.0)
    }
    fn format_param(&self, id: u32) -> String {
        let params = self.store.params();
        params
            .get_plain(id)
            .and_then(|v| params.format_value(id, v))
            .unwrap_or_default()
    }
    fn get_meter(&self, id: u32) -> f32 {
        self.host.get_meter(id)
    }
    fn get_state(&self) -> Vec<u8> {
        self.host.get_state()
    }
    fn set_state(&self, data: Vec<u8>) {
        self.host.set_state(data);
    }
    fn transport(&self) -> Option<TransportInfo> {
        self.host.transport()
    }
}

/// `key = value` lines. `{}` on `f64` prints the shortest text that parses
/// back to the same value, so the form round-trips exactly.
fn write_text(entries: &[(String, f64)]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (key, value) in entries {
        let _ = writeln!(out, "{key} = {value}");
    }
    out
}

/// Parse `key = value` lines; blank lines, `#` comments, lines without `=`
/// and non-finite or unparsable values are skipped.
fn parse_text(text: &str) -> impl Iterator<Item = (&str, f64)> {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        let value: f64 = value.trim().parse().ok()?;
        value.is_finite().then_some((key.trim(), value))
    })
}
