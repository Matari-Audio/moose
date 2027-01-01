//! "A new version is out": the update check every plugin editor shares.
//!
//! A plugin has no launcher to look for updates, so its editor does. Opening an editor asks the
//! configured feed, at most once a day per product, which release is current. A newer one raises
//! [`UpdateChecker::prompt`], which the editor bridge draws. With an installer registered
//! ([`set_installer`]) a signed release is installed first, and the prompt says so; without one
//! the prompt links to the download page.
//!
//! - **Silent by default:** without `MOOSE_DEFAULT_UPDATE_ENDPOINT` (compile time) or
//!   `MOOSE_UPDATE_ENDPOINT` (run time) nothing touches the network.
//! - **Never on plugin scan:** only an opened editor checks. Validators, test harnesses and CI
//!   never do.
//! - **Shared between processes:** the answer, a snooze and a skipped version live in one small
//!   file per product, so ten instances in three hosts make one request.
//! - **Private:** a request names the product and channel, never the user or installed version.
//!
//! Single-product distributions may set `MOOSE_UPDATE_NAMESPACE=Publisher/Product`
//! when building to keep update requests and receipts separate from the host identifier.
//!
//! **Real-time contract:** never call this from an audio thread.
//!
//! Feed: `GET <endpoint>?product=<id>&channel=<stable|preview>` answers
//! `{"name", "version", "url", "highlights": []}`, or 404 when nothing is published. A release
//! that can be installed adds `"record"`, `"signature"` and `"download_base"`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::diagnostics::{json, platform, transport};

const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;
const RETRY_BASE_MS: u64 = 15 * 60 * 1000;
/// How long [`UpdateChecker::snooze`] hides the prompt.
pub const SNOOZE_MS: u64 = 3 * DAY_MS;
const MAX_FEED_BYTES: usize = 16 * 1024;
const MAX_HIGHLIGHTS: usize = 3;
const MAX_TEXT_CHARS: usize = 200;

static STORE_MANAGED: AtomicBool = AtomicBool::new(false);
static INSTALLER: OnceLock<Installer> = OnceLock::new();
static CHECKERS: Mutex<Vec<Arc<UpdateChecker>>> = Mutex::new(Vec::new());

/// Turns update checks off for this build, for editions a store updates itself.
pub fn disable_for_store_build() {
    STORE_MANAGED.store(true, Ordering::Release);
}

/// Which releases a user is offered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateChannel {
    #[default]
    Stable,
    Preview,
}

impl UpdateChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Preview => "preview",
        }
    }
}

/// A published release.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateRelease {
    pub name: String,
    pub version: String,
    /// The download page, on the feed's own host or GitHub.
    pub url: String,
    /// Up to three one-line changes.
    pub highlights: Vec<String>,
    /// The signed text naming every platform's archive; empty when it can't be installed from here.
    pub record: String,
    /// Hex signature over `record`.
    pub signature: String,
    /// Prefix of an archive's address, on the feed's own host; the signed record has the rest.
    pub download_base: String,
}

/// What an installer is asked to do. It runs on a background thread.
#[derive(Clone, Copy, Debug)]
pub struct InstallRequest<'a> {
    pub release: &'a UpdateRelease,
    /// A private folder for this product's download and lock.
    pub work_dir: &'a Path,
    /// The user pressed Update, so the system may ask for an administrator.
    pub may_ask_permission: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    /// On disk, now or since earlier; the host loads it when it next starts.
    Installed,
    /// The plugin's folder needs an administrator; ask the user to press Update.
    NeedsPermission,
    /// This copy can't be replaced from here (a development link, a standalone app).
    Unsupported,
    Failed,
}

pub type Installer = fn(&InstallRequest<'_>) -> InstallOutcome;

/// Registers what installs releases in this process. The first call wins.
pub fn set_installer(installer: Installer) {
    let _ = INSTALLER.set(installer);
}

/// A release to tell the user about, and what they can do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub release: UpdateRelease,
    pub stage: PromptStage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptStage {
    /// Offer the download page.
    Download,
    /// Offer to install it: [`UpdateChecker::install`].
    Update,
    /// The user pressed Update and it is running.
    Installing,
    /// Installed; it runs once the host has restarted.
    Installed,
}

/// What the last check found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    /// Not checked yet.
    Idle,
    Checking,
    Current,
    Available(UpdateRelease),
    /// Installed; it runs once the host has restarted.
    Installed(UpdateRelease),
    /// The feed could not be reached or understood; retried later.
    Failed,
}

/// What survives between processes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Saved {
    channel: String,
    checked_at: u64,
    retry_after: u64,
    failures: u64,
    snoozed_until: u64,
    skipped_version: String,
    /// After a failed automatic install.
    install_retry_after: u64,
    /// 1 when the user turned automatic installs off.
    manual: u64,
    release: UpdateRelease,
}

impl Saved {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut saved = Self::default();
        for (key, value) in json::parse_fields(bytes)? {
            match key.as_str() {
                "channel" => saved.channel = value.into_string()?,
                "checked_at" => saved.checked_at = value.as_u64()?,
                "retry_after" => saved.retry_after = value.as_u64()?,
                "failures" => saved.failures = value.as_u64()?,
                "snoozed_until" => saved.snoozed_until = value.as_u64()?,
                "skipped_version" => saved.skipped_version = value.into_string()?,
                "install_retry_after" => saved.install_retry_after = value.as_u64()?,
                "manual" => saved.manual = value.as_u64()?,
                "record" => saved.release.record = value.into_string()?,
                "signature" => saved.release.signature = value.into_string()?,
                "download_base" => saved.release.download_base = value.into_string()?,
                "name" => saved.release.name = value.into_string()?,
                "version" => saved.release.version = value.into_string()?,
                "url" => saved.release.url = value.into_string()?,
                "highlights" => saved.release.highlights = value.into_strings()?,
                _ => {}
            }
        }
        Some(saved)
    }

    fn to_json(&self) -> String {
        let text = |key: &str, value: &str| {
            let mut out = format!("\"{key}\":\"");
            json::push_escaped(&mut out, value);
            out.push('"');
            out
        };
        let highlights: Vec<String> = self
            .release
            .highlights
            .iter()
            .map(|line| {
                let mut out = String::from("\"");
                json::push_escaped(&mut out, line);
                out.push('"');
                out
            })
            .collect();
        format!(
            "{{{},{},{},{},\"install_retry_after\":{},\"manual\":{},\"checked_at\":{},\"retry_after\":{},\"failures\":{},\"snoozed_until\":{},{},{},{},{},\"highlights\":[{}]}}\n",
            text("channel", &self.channel),
            text("record", &self.release.record),
            text("signature", &self.release.signature),
            text("download_base", &self.release.download_base),
            self.install_retry_after,
            self.manual,
            self.checked_at,
            self.retry_after,
            self.failures,
            self.snoozed_until,
            text("skipped_version", &self.skipped_version),
            text("name", &self.release.name),
            text("version", &self.release.version),
            text("url", &self.release.url),
            highlights.join(","),
        )
    }

    fn is_install_backing_off(&self) -> bool {
        let now = platform::now_unix_ms();
        now < self.install_retry_after && self.install_retry_after - now <= DAY_MS
    }

    /// A check at `now` would repeat one that already answered, or that failed moments ago.
    fn is_settled(&self, channel: UpdateChannel, now: u64) -> bool {
        // `checked_sub` is `None` when the clock moved back; check again then.
        let fresh = self.checked_at > 0
            && now
                .checked_sub(self.checked_at)
                .is_some_and(|age| age < DAY_MS);
        let backing_off = now < self.retry_after && self.retry_after - now <= DAY_MS;
        self.channel == channel.as_str() && (fresh || backing_off)
    }

    fn record(&mut self, answer: FeedAnswer, channel: UpdateChannel, now: u64) {
        if self.channel != channel.as_str() {
            channel.as_str().clone_into(&mut self.channel);
            self.release = UpdateRelease::default();
            self.checked_at = 0;
        }
        match answer {
            FeedAnswer::Release(release) => self.release = release,
            FeedAnswer::NothingPublished => self.release = UpdateRelease::default(),
            FeedAnswer::Failed => {
                let wait = RETRY_BASE_MS << self.failures.min(6);
                self.failures = self.failures.saturating_add(1);
                self.retry_after = now.saturating_add(wait.min(DAY_MS));
                return;
            }
        }
        self.checked_at = now;
        self.retry_after = 0;
        self.failures = 0;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FeedAnswer {
    Release(UpdateRelease),
    NothingPublished,
    Failed,
}

type Fetch = dyn Fn(&str, UpdateChannel) -> FeedAnswer + Send + Sync;
type Wake = Box<dyn Fn() + Send>;

struct State {
    channel: UpdateChannel,
    saved: Saved,
    checking: bool,
    /// Bumped by a channel change, so a check in flight for the old channel is dropped.
    generation: u64,
    wakes: Vec<Wake>,
    install: Install,
    /// The version `install` is about; a newer release starts over.
    install_version: String,
}

/// This loaded copy's attempt at installing a release. Not shared: another format of the plugin
/// may sit in a folder that needs its own install.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Install {
    #[default]
    NotTried,
    /// In the background, so there is nothing to show yet.
    Automatic,
    /// The user pressed Update.
    Asked,
    NeedsPermission,
    /// Failed or not possible here: offer the download page.
    GaveUp,
    Done,
    /// Done, and the user closed the note about it.
    Acknowledged,
}

/// One product's update state in this process; get it with [`checker`].
pub struct UpdateChecker {
    product: String,
    installed: String,
    path: PathBuf,
    fetch: Option<Box<Fetch>>,
    installer: Option<Installer>,
    /// Held around every use of the file, and taken before `state`. The UI thread takes only
    /// `state`, so it never waits for a disk.
    file: Mutex<()>,
    state: Mutex<State>,
    revision: AtomicU32,
}

impl std::fmt::Debug for UpdateChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateChecker")
            .field("product", &self.product)
            .field("installed", &self.installed)
            .finish_non_exhaustive()
    }
}

// A single-product distribution can separate its public update identity and
// local receipts from a legacy DAW identifier. Never use unchecked path components.
fn identity(configured: Option<&str>, product: &str) -> (PathBuf, String) {
    if let Some((vendor, name)) = configured.and_then(|s| s.split_once('/'))
        && [vendor, name]
            .iter()
            .all(|s| platform::sanitize_plugin_id(s) == *s)
    {
        return (
            platform::vendor_data_dir(vendor, "updates"),
            name.to_owned(),
        );
    }
    (
        platform::app_data_dir("updates"),
        platform::sanitize_plugin_id(product),
    )
}

/// The checker for `product` at its `installed` version, shared by every instance in the process.
#[must_use]
pub fn checker(product: &str, installed: &str) -> Arc<UpdateChecker> {
    let (dir, product) = identity(option_env!("MOOSE_UPDATE_NAMESPACE"), product);
    let mut all = lock(&CHECKERS);
    if let Some(found) = all.iter().find(|c| c.product == product) {
        return Arc::clone(found);
    }
    let fetch = network_feed().map(|endpoint| -> Box<Fetch> {
        Box::new(move |product, channel| fetch_release(&endpoint, product, channel))
    });
    let made = Arc::new(UpdateChecker::new(&dir, &product, installed, fetch));
    all.push(Arc::clone(&made));
    made
}

impl UpdateChecker {
    fn new(dir: &Path, product: &str, installed: &str, fetch: Option<Box<Fetch>>) -> Self {
        Self {
            product: product.to_owned(),
            installed: installed.to_owned(),
            path: dir.join(format!("{product}.json")),
            fetch,
            installer: None,
            file: Mutex::new(()),
            state: Mutex::new(State {
                channel: UpdateChannel::Stable,
                saved: Saved::default(),
                checking: false,
                generation: 0,
                wakes: Vec::new(),
                install: Install::NotTried,
                install_version: String::new(),
            }),
            revision: AtomicU32::new(0),
        }
    }

    /// Whether this build can check at all; when `false`, hide any update controls.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.fetch.is_some() && !STORE_MANAGED.load(Ordering::Acquire)
    }

    /// Checks in the background unless a recent answer exists. `wake` runs off the calling
    /// thread once there is something new to draw. Returns immediately.
    pub fn check_if_due(self: &Arc<Self>, wake: impl Fn() + Send + 'static) {
        self.spawn_check(false, Box::new(wake));
    }

    /// Checks now, for a "Check for updates" button.
    pub fn check_now(self: &Arc<Self>, wake: impl Fn() + Send + 'static) {
        self.spawn_check(true, Box::new(wake));
    }

    fn spawn_check(self: &Arc<Self>, force: bool, wake: Wake) {
        if !self.is_enabled() {
            return;
        }
        {
            let mut state = lock(&self.state);
            if !force
                && state
                    .saved
                    .is_settled(state.channel, platform::now_unix_ms())
            {
                return;
            }
            state.wakes.push(wake);
            if std::mem::replace(&mut state.checking, true) {
                return;
            }
        }
        self.bump();
        // The host may unload the plugin while the request is in flight.
        crate::tasks::pin_module_for_shared_workers();
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("moose-update-check".into())
            .spawn(move || this.run_check(force));
        if spawned.is_err() {
            self.finish();
        }
    }

    fn run_check(&self, mut force: bool) {
        loop {
            let (channel, generation) = {
                let state = lock(&self.state);
                (state.channel, state.generation)
            };
            let now = platform::now_unix_ms();
            let settled = !force && self.load().is_settled(channel, now);
            let answer = (!settled)
                .then(|| {
                    self.fetch
                        .as_ref()
                        .map(|fetch| fetch(&self.product, channel))
                })
                .flatten();
            let file = lock(&self.file);
            // Re-read, so another process's snooze during the request is kept.
            let mut saved = self.load();
            if let Some(answer) = answer {
                saved.record(answer, channel, now);
                self.store(&saved);
            }
            let mut state = lock(&self.state);
            if state.generation != generation {
                // The channel changed meanwhile: this answer is for the wrong one.
                force = true;
                continue;
            }
            state.saved = saved;
            drop(state);
            drop(file);
            break;
        }
        // Claimed first, so the prompt never offers what is about to install itself.
        let install = self.begin_automatic_install();
        let wakes = self.finish();
        if install {
            self.run_install(false);
            for wake in wakes {
                wake();
            }
        }
    }

    fn finish(&self) -> Vec<Wake> {
        let wakes = {
            let mut state = lock(&self.state);
            state.checking = false;
            std::mem::take(&mut state.wakes)
        };
        self.bump();
        for wake in &wakes {
            wake();
        }
        wakes
    }

    /// Whether the running distribution registered a signed archive installer.
    #[must_use]
    pub fn has_installer(&self) -> bool {
        self.installer().is_some()
    }

    fn installer(&self) -> Option<Installer> {
        self.installer.or_else(|| INSTALLER.get().copied())
    }

    /// The offered release, when it is newer than this copy.
    fn newer<'a>(&self, state: &'a State) -> Option<&'a UpdateRelease> {
        let saved = &state.saved;
        (saved.channel == state.channel.as_str()
            && is_newer(&saved.release.version, &self.installed))
        .then_some(&saved.release)
    }

    /// Where installing the offered release stands.
    fn install_state(state: &State) -> Install {
        if state.install_version == state.saved.release.version {
            state.install
        } else {
            Install::NotTried
        }
    }

    fn start_install(state: &mut State, install: Install) {
        state.install = install;
        state
            .install_version
            .clone_from(&state.saved.release.version);
    }

    fn can_install(&self, release: &UpdateRelease) -> bool {
        self.has_installer() && !release.signature.is_empty()
    }

    /// Claims the automatic install when one is due.
    fn begin_automatic_install(&self) -> bool {
        let mut state = lock(&self.state);
        let saved = &state.saved;
        let due = self.is_enabled()
            && !is_running(state.install)
            && Self::install_state(&state) == Install::NotTried
            && saved.manual == 0
            && !saved.is_install_backing_off()
            && saved.skipped_version != saved.release.version
            && self
                .newer(&state)
                .is_some_and(|release| self.can_install(release));
        if due {
            Self::start_install(&mut state, Install::Automatic);
        }
        due
    }

    /// Installs the offered release now, for an Update button. The system may ask for an
    /// administrator. Returns immediately; `wake` runs when it is done.
    pub fn install(self: &Arc<Self>, wake: impl Fn() + Send + 'static) {
        {
            let mut state = lock(&self.state);
            if is_running(state.install) || !self.newer(&state).is_some_and(|r| self.can_install(r))
            {
                return;
            }
            Self::start_install(&mut state, Install::Asked);
        }
        self.bump();
        crate::tasks::pin_module_for_shared_workers();
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("moose-update-install".into())
            .spawn(move || {
                this.run_install(true);
                wake();
            });
        if spawned.is_err() {
            lock(&self.state).install = Install::GaveUp;
            self.bump();
        }
    }

    fn run_install(&self, asked: bool) {
        let release = lock(&self.state).saved.release.clone();
        let work_dir = self.path.with_extension("");
        let outcome = self
            .installer()
            .map_or(InstallOutcome::Unsupported, |install| {
                install(&InstallRequest {
                    release: &release,
                    work_dir: &work_dir,
                    may_ask_permission: asked,
                })
            });
        if outcome == InstallOutcome::Failed && !asked {
            // Not another large download for every editor opened today.
            let until = platform::now_unix_ms().saturating_add(DAY_MS);
            self.save(&|saved| saved.install_retry_after = until);
        }
        lock(&self.state).install = match outcome {
            InstallOutcome::Installed => Install::Done,
            InstallOutcome::NeedsPermission => Install::NeedsPermission,
            InstallOutcome::Unsupported | InstallOutcome::Failed => Install::GaveUp,
        };
        self.bump();
    }

    /// Closes the note about an installed release in this process.
    pub fn acknowledge(&self) {
        let mut state = lock(&self.state);
        if state.install == Install::Done {
            state.install = Install::Acknowledged;
            drop(state);
            self.bump();
        }
    }

    /// Whether new releases are installed without asking. On by default.
    #[must_use]
    pub fn is_automatic(&self) -> bool {
        lock(&self.state).saved.manual == 0
    }

    /// Turns automatic installs on or off for this product, in every host.
    pub fn set_automatic(self: &Arc<Self>, automatic: bool) {
        self.edit(move |saved| saved.manual = u64::from(!automatic));
    }

    #[must_use]
    pub fn status(&self) -> UpdateStatus {
        let state = lock(&self.state);
        if state.checking {
            UpdateStatus::Checking
        } else if state.saved.channel != state.channel.as_str() {
            UpdateStatus::Idle
        } else if let Some(release) = self.newer(&state) {
            if matches!(
                Self::install_state(&state),
                Install::Done | Install::Acknowledged
            ) {
                UpdateStatus::Installed(release.clone())
            } else {
                UpdateStatus::Available(release.clone())
            }
        } else if state.saved.failures > 0 {
            UpdateStatus::Failed
        } else if state.saved.checked_at > 0 {
            UpdateStatus::Current
        } else {
            UpdateStatus::Idle
        }
    }

    /// The release to tell the user about now: newer, and neither skipped nor snoozed.
    #[must_use]
    pub fn prompt(&self) -> Option<Prompt> {
        if !self.is_enabled() {
            return None;
        }
        let state = lock(&self.state);
        let saved = &state.saved;
        let now = platform::now_unix_ms();
        let snoozed = now < saved.snoozed_until && saved.snoozed_until - now <= SNOOZE_MS;
        let release = self
            .newer(&state)
            .filter(|release| release.version != saved.skipped_version)?;
        let shown = match Self::install_state(&state) {
            Install::Done => PromptStage::Installed,
            Install::Asked => PromptStage::Installing,
            Install::Automatic | Install::Acknowledged => return None,
            _ if snoozed => return None,
            Install::NeedsPermission => PromptStage::Update,
            Install::NotTried if self.can_install(release) && !saved.is_install_backing_off() => {
                PromptStage::Update
            }
            Install::NotTried | Install::GaveUp => PromptStage::Download,
        };
        Some(Prompt {
            release: release.clone(),
            stage: shown,
        })
    }

    /// Changes whenever [`Self::status`] or [`Self::prompt`] may have.
    #[must_use]
    pub fn revision(&self) -> u32 {
        self.revision.load(Ordering::Acquire)
    }

    /// Hides the prompt in every plugin instance for [`SNOOZE_MS`].
    pub fn snooze(self: &Arc<Self>) {
        let until = platform::now_unix_ms().saturating_add(SNOOZE_MS);
        self.edit(move |saved| saved.snoozed_until = until);
    }

    /// Hides the prompt until a release after the offered one.
    pub fn skip(self: &Arc<Self>) {
        let version = lock(&self.state).saved.release.version.clone();
        self.edit(move |saved| saved.skipped_version.clone_from(&version));
    }

    /// Selects the channel. The next check uses it; the old channel's answer is dropped.
    pub fn set_channel(&self, channel: UpdateChannel) {
        let mut state = lock(&self.state);
        if state.channel != channel {
            state.channel = channel;
            state.generation = state.generation.wrapping_add(1);
            drop(state);
            self.bump();
        }
    }

    /// Applies `change` here at once, and to the shared file on a worker: this runs on the UI thread.
    fn edit(self: &Arc<Self>, change: impl Fn(&mut Saved) + Send + 'static) {
        change(&mut lock(&self.state).saved);
        self.bump();
        crate::tasks::pin_module_for_shared_workers();
        let this = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("moose-update-save".into())
            .spawn(move || {
                this.save(&change);
            });
    }

    /// Applies `change` to the shared file, and here: a check that finished in between replaced the
    /// state with the file's.
    fn save(&self, change: &dyn Fn(&mut Saved)) {
        let _file = lock(&self.file);
        let mut saved = self.load();
        change(&mut saved);
        self.store(&saved);
        change(&mut lock(&self.state).saved);
    }

    fn load(&self) -> Saved {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| Saved::parse(&bytes))
            .unwrap_or_default()
    }

    /// Best effort: without the file the next process checks again.
    fn store(&self, saved: &Saved) {
        let _ = crate::file::write(&self.path, saved.to_json());
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
}

fn is_running(install: Install) -> bool {
    matches!(install, Install::Automatic | Install::Asked)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The feed to use, when one is configured and this process may use the network.
fn network_feed() -> Option<String> {
    if !transport::background_network_allowed() {
        return None;
    }
    let chosen = std::env::var("MOOSE_UPDATE_ENDPOINT")
        .ok()
        .filter(|url| !url.trim().is_empty());
    // Developers run debug builds all day; only an explicit endpoint makes those check.
    if chosen.is_none() && cfg!(debug_assertions) {
        return None;
    }
    let url = chosen
        .as_deref()
        .or(option_env!("MOOSE_DEFAULT_UPDATE_ENDPOINT"))?
        .trim();
    (transport::is_valid_https_endpoint(url) && !url.contains(['?', '#'])).then(|| url.to_owned())
}

fn fetch_release(endpoint: &str, product: &str, channel: UpdateChannel) -> FeedAnswer {
    // `product` is already limited to URL-safe characters by `sanitize_plugin_id`.
    let url = format!("{endpoint}?product={product}&channel={}", channel.as_str());
    match transport::get(&url, MAX_FEED_BYTES) {
        Some((200, body)) => {
            parse_release(&body, endpoint).map_or(FeedAnswer::Failed, FeedAnswer::Release)
        }
        Some((404, _)) => FeedAnswer::NothingPublished,
        _ => FeedAnswer::Failed,
    }
}

fn parse_release(body: &[u8], endpoint: &str) -> Option<UpdateRelease> {
    let mut release = UpdateRelease::default();
    for (key, value) in json::parse_fields(body)? {
        match key.as_str() {
            "name" => release.name = one_line(&value.into_string()?),
            "version" => release.version = value.into_string()?,
            "url" => release.url = value.into_string()?,
            "record" => release.record = value.into_string()?,
            "signature" => release.signature = value.into_string()?,
            "download_base" => release.download_base = value.into_string()?,
            "highlights" => {
                release.highlights = value
                    .into_strings()?
                    .iter()
                    .take(MAX_HIGHLIGHTS)
                    .map(|line| one_line(line))
                    .collect();
            }
            _ => {}
        }
    }
    Version::parse(&release.version)?;
    let host = url_host(&release.url)?;
    if url_host(&release.download_base) != url_host(endpoint) {
        // Nothing to install from; the release can still be announced.
        release.signature.clear();
    }
    let trusted = Some(host) == url_host(endpoint) || host == "github.com";
    (trusted && transport::is_valid_https_endpoint(&release.url) && !release.name.is_empty())
        .then_some(release)
}

fn url_host(url: &str) -> Option<&str> {
    url.strip_prefix("https://")?.split(['/', '?', '#']).next()
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn is_newer(candidate: &str, installed: &str) -> bool {
    match (Version::parse(candidate), Version::parse(installed)) {
        (Some(candidate), Some(installed)) => candidate > installed,
        _ => false,
    }
}

/// Semver precedence. Field and variant order give it: a release sorts after its pre-releases,
/// a number before a word, and a shorter pre-release before a longer one it starts.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version<'a> {
    core: [u64; 3],
    stage: Stage<'a>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage<'a> {
    Pre(Vec<Identifier<'a>>),
    Release,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier<'a> {
    Number(u64),
    Word(&'a str),
}

impl<'a> Version<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v').split('+').next()?;
        let (core_text, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core_text.split('.').map(|part| part.parse::<u64>().ok());
        let core = [parts.next()??, parts.next()??, parts.next()??];
        if parts.next().is_some() {
            return None;
        }
        let stage = pre.map_or(Stage::Release, |pre| {
            Stage::Pre(
                pre.split('.')
                    .map(|id| id.parse().map_or(Identifier::Word(id), Identifier::Number))
                    .collect(),
            )
        });
        Some(Self { core, stage })
    }
}

#[cfg(all(test, not(miri)))]
#[path = "updates_tests.rs"]
mod tests;

/// Streams an archive to `to`: `Ok` only for a 200 of at most `max_bytes`.
#[doc(hidden)]
pub fn download(url: &str, to: &Path, max_bytes: u64) -> std::io::Result<()> {
    transport::download(url, to, max_bytes)
}

/// Builds a checker for editor tests that already found `release`, storing under `dir`.
#[doc(hidden)]
#[must_use]
pub fn checker_offering(
    dir: &Path,
    version: &str,
    release: UpdateRelease,
    installer: Option<Installer>,
) -> Arc<UpdateChecker> {
    let fetch: Box<Fetch> = Box::new(move |_, _| FeedAnswer::Release(release.clone()));
    let mut checker = UpdateChecker::new(dir, "test", version, Some(fetch));
    checker.installer = installer;
    checker.run_check(true);
    Arc::new(checker)
}
