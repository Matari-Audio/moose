use super::*;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::Duration;

const FEED: &str = "https://plugins.example/api/latest";

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("moose-updates-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn release(version: &str) -> UpdateRelease {
    UpdateRelease {
        name: "Synth \"X\"".into(),
        version: version.into(),
        url: "https://plugins.example/synth".into(),
        highlights: vec!["Louder — ü".into()],
        ..UpdateRelease::default()
    }
}

/// The prompt for a release that can only be downloaded by hand.
fn offered(version: &str) -> Prompt {
    Prompt {
        release: release(version),
        stage: PromptStage::Download,
    }
}

/// A checker whose feed answers `answer`, and how often it was asked.
fn fake(
    dir: &TempDir,
    installed: &str,
    answer: FeedAnswer,
) -> (Arc<UpdateChecker>, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let fetch: Box<Fetch> = Box::new(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        answer.clone()
    });
    (
        Arc::new(UpdateChecker::new(&dir.0, "synth", installed, Some(fetch))),
        asked,
    )
}

fn open_editor(checker: &Arc<UpdateChecker>) {
    let (tx, rx) = mpsc::channel();
    checker.check_if_due(move || {
        let _ = tx.send(());
    });
    // Disconnects at once when no check was due.
    let _ = rx.recv_timeout(Duration::from_secs(10));
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out: {what}");
}

#[test]
fn versions_follow_the_semver_precedence_example() {
    // The ordering semver.org §11 gives, then a numeric (not textual) core.
    let order = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.2.0",
        "1.10.0",
    ];
    for (i, older) in order.iter().enumerate() {
        for (j, newer) in order.iter().enumerate() {
            assert_eq!(is_newer(newer, older), j > i, "{newer} over {older}");
        }
    }
    assert!(is_newer("v1.0.1", "1.0.0"));
    assert!(!is_newer("1.0.0+build.9", "1.0.0"));
    for junk in ["", "1", "1.2", "1.2.3.4", "one.two.three"] {
        assert!(!is_newer(junk, "0.0.1"), "{junk:?} is never an update");
    }
}

#[test]
fn a_newer_release_prompts_and_one_request_serves_every_process() {
    let dir = TempDir::new("shared");
    let (first, asked) = fake(&dir, "1.0.0", FeedAnswer::Release(release("1.1.0")));
    assert_eq!(first.prompt(), None);
    open_editor(&first);
    assert_eq!(first.prompt(), Some(offered("1.1.0")));
    open_editor(&first);
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    let (second, asked) = fake(&dir, "1.0.0", FeedAnswer::Failed);
    open_editor(&second);
    assert_eq!(second.prompt(), Some(offered("1.1.0")));
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    // Once the user has installed it, the same cached answer stays quiet.
    let (updated, _) = fake(&dir, "1.1.0", FeedAnswer::Failed);
    open_editor(&updated);
    assert_eq!(updated.prompt(), None);
    assert_eq!(updated.status(), UpdateStatus::Current);
}

#[test]
fn skip_lasts_until_the_next_release_and_reaches_other_processes() {
    let dir = TempDir::new("skip");
    let (checker, _) = fake(&dir, "1.0.0", FeedAnswer::Release(release("1.1.0")));
    open_editor(&checker);
    checker.skip();
    assert_eq!(checker.prompt(), None);
    assert!(matches!(checker.status(), UpdateStatus::Available(_)));
    wait_for("the skip is saved", || {
        checker.load().skipped_version == "1.1.0"
    });

    let (next, _) = fake(&dir, "1.0.0", FeedAnswer::Release(release("1.2.0")));
    open_editor(&next);
    assert_eq!(next.prompt(), None);
    next.run_check(true);
    assert_eq!(next.prompt(), Some(offered("1.2.0")));
}

#[test]
fn snooze_hides_the_prompt_for_a_bounded_time() {
    let dir = TempDir::new("snooze");
    let (checker, _) = fake(&dir, "1.0.0", FeedAnswer::Release(release("1.1.0")));
    open_editor(&checker);
    checker.snooze();
    assert_eq!(checker.prompt(), None);
    let now = platform::now_unix_ms();
    lock(&checker.state).saved.snoozed_until = now.saturating_sub(1);
    assert!(
        checker.prompt().is_some(),
        "it returns when the snooze ends"
    );
    lock(&checker.state).saved.snoozed_until = now + 100 * SNOOZE_MS;
    assert!(
        checker.prompt().is_some(),
        "a wrong clock cannot hide it forever"
    );
}

#[test]
fn failures_back_off_up_to_a_day_and_keep_the_known_release() {
    let mut saved = Saved::default();
    saved.record(
        FeedAnswer::Release(release("1.1.0")),
        UpdateChannel::Stable,
        1,
    );
    let mut now = 2 * DAY_MS;
    let mut last = 0;
    for _ in 0..80 {
        saved.record(FeedAnswer::Failed, UpdateChannel::Stable, now);
        let wait = saved.retry_after - now;
        assert!(wait >= last && wait <= DAY_MS);
        assert!(saved.is_settled(UpdateChannel::Stable, now));
        assert!(!saved.is_settled(UpdateChannel::Stable, saved.retry_after));
        (last, now) = (wait, saved.retry_after);
    }
    assert_eq!(saved.release, release("1.1.0"));
    saved.record(FeedAnswer::NothingPublished, UpdateChannel::Stable, now);
    assert_eq!((saved.failures, saved.retry_after), (0, 0));
    assert!(
        !saved.is_settled(UpdateChannel::Stable, now - 1),
        "the clock moved back"
    );
}

#[test]
fn a_channel_change_drops_the_other_channels_release() {
    let dir = TempDir::new("channel");
    let fetch: Box<Fetch> = Box::new(|_, channel| {
        FeedAnswer::Release(release(match channel {
            UpdateChannel::Stable => "1.0.0",
            UpdateChannel::Preview => "2.0.0-beta.1",
        }))
    });
    let checker = Arc::new(UpdateChecker::new(&dir.0, "synth", "1.0.0", Some(fetch)));
    checker.set_channel(UpdateChannel::Preview);
    open_editor(&checker);
    assert_eq!(checker.prompt(), Some(offered("2.0.0-beta.1")));
    checker.set_channel(UpdateChannel::Stable);
    assert_eq!(
        (checker.prompt(), checker.status()),
        (None, UpdateStatus::Idle)
    );
    open_editor(&checker);
    assert_eq!(checker.status(), UpdateStatus::Current);
}

#[test]
fn saved_state_round_trips_and_damage_is_ignored() {
    let mut saved = Saved {
        skipped_version: "1.0.9".into(),
        snoozed_until: 7,
        ..Saved::default()
    };
    saved.record(
        FeedAnswer::Release(release("1.1.0")),
        UpdateChannel::Preview,
        42,
    );
    let text = saved.to_json();
    assert_eq!(Saved::parse(text.as_bytes()), Some(saved));
    for cut in 0..text.trim_end().len() {
        assert_eq!(Saved::parse(&text.as_bytes()[..cut]), None, "cut at {cut}");
    }
}

#[test]
fn feed_answers_are_checked_before_they_are_shown() {
    let feed = |url: &str, version: &str| {
        format!(
            r#"{{"schema":1,"name":"SYNTH","version":"{version}","url":"{url}","highlights":["a\nb","c","d","e"],"extra":{{"x":[1]}}}}"#
        )
    };
    let good = parse_release(
        feed("https://plugins.example/s#download", "1.2.3").as_bytes(),
        FEED,
    )
    .expect("a good answer");
    assert_eq!(good.highlights, ["a b", "c", "d"]);
    assert!(parse_release(feed("https://github.com/a/b", "1.2.3").as_bytes(), FEED).is_some());
    for (url, version) in [
        ("https://evil.example/s", "1.2.3"),
        ("https://plugins.example.evil.example/s", "1.2.3"),
        ("https://plugins.example@evil.example/s", "1.2.3"),
        ("http://plugins.example/s", "1.2.3"),
        ("https://plugins.example/a b", "1.2.3"),
        ("https://plugins.example/s", "latest"),
    ] {
        assert_eq!(
            parse_release(feed(url, version).as_bytes(), FEED),
            None,
            "{url} {version}"
        );
    }
    assert_eq!(parse_release(b"<html>", FEED), None);
}

#[test]
fn test_processes_never_reach_the_network() {
    assert_eq!(network_feed(), None);
    let checker = checker("synth", "1.0.0");
    assert!(!checker.is_enabled());
    checker.check_if_due(|| panic!("no check may run"));
    assert_eq!(checker.status(), UpdateStatus::Idle);
}

/// A release this process can install, and a checker that does it with `installer`.
fn installable(dir: &TempDir, installer: Installer) -> Arc<UpdateChecker> {
    let signed = UpdateRelease {
        record: "line one\nline two\n".into(),
        signature: "ab".into(),
        download_base: "https://plugins.example/file?key=".into(),
        ..release("1.1.0")
    };
    let fetch: Box<Fetch> = Box::new(move |_, _| FeedAnswer::Release(signed.clone()));
    let mut checker = UpdateChecker::new(&dir.0, "synth", "1.0.0", Some(fetch));
    checker.installer = Some(installer);
    Arc::new(checker)
}

fn stage(checker: &UpdateChecker) -> Option<PromptStage> {
    checker.prompt().map(|prompt| prompt.stage)
}

fn check(checker: &Arc<UpdateChecker>) {
    open_editor(checker);
    wait_for("the install to finish", || {
        lock(&checker.state).install != Install::Automatic
    });
}

#[test]
fn a_signed_release_installs_itself_and_then_says_so() {
    let dir = TempDir::new("auto");
    let checker = installable(&dir, |request| {
        assert!(!request.may_ask_permission, "nobody pressed anything");
        InstallOutcome::Installed
    });
    check(&checker);
    assert_eq!(stage(&checker), Some(PromptStage::Installed));
    assert!(matches!(checker.status(), UpdateStatus::Installed(_)));
    // "Got it" closes the note here. The plugin's other formats are separate copies, and still
    // install it.
    checker.acknowledge();
    assert_eq!(stage(&checker), None);
    assert!(matches!(checker.status(), UpdateStatus::Installed(_)));
    let other_format = installable(&dir, |_| InstallOutcome::Installed);
    check(&other_format);
    assert_eq!(stage(&other_format), Some(PromptStage::Installed));
    // A host that stays open for weeks gets the next release too.
    lock(&checker.state).saved.release.version = "1.2.0".into();
    assert_eq!(stage(&checker), Some(PromptStage::Update));
    assert!(checker.begin_automatic_install());
}

#[test]
fn drawing_the_prompt_never_waits_for_the_file() {
    let dir = TempDir::new("slow-disk");
    let checker = installable(&dir, |_| InstallOutcome::Installed);
    check(&checker);
    let slow_disk = lock(&checker.file);
    let (tx, rx) = mpsc::channel();
    let drawing = Arc::clone(&checker);
    std::thread::spawn(move || {
        drawing.snooze();
        drawing.acknowledge();
        let _ = tx.send(drawing.prompt());
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(None));
    drop(slow_disk);
}

#[test]
fn a_protected_folder_asks_for_the_button_and_only_the_button_may_prompt() {
    let dir = TempDir::new("admin");
    let checker = installable(&dir, |request| {
        if request.may_ask_permission {
            InstallOutcome::Installed
        } else {
            InstallOutcome::NeedsPermission
        }
    });
    check(&checker);
    assert_eq!(stage(&checker), Some(PromptStage::Update));
    let (tx, rx) = mpsc::channel();
    checker.install(move || tx.send(()).unwrap());
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(stage(&checker), Some(PromptStage::Installed));
}

#[test]
fn a_failed_install_offers_the_download_page_and_waits_a_day() {
    static TRIES: AtomicUsize = AtomicUsize::new(0);
    fn fail(_: &InstallRequest<'_>) -> InstallOutcome {
        TRIES.fetch_add(1, Ordering::SeqCst);
        InstallOutcome::Failed
    }
    let dir = TempDir::new("fail");
    for _ in 0..3 {
        let checker = installable(&dir, fail);
        check(&checker);
        assert_eq!(stage(&checker), Some(PromptStage::Download));
    }
    assert_eq!(TRIES.load(Ordering::SeqCst), 1);
}

#[test]
fn turned_off_skipped_or_unsigned_releases_are_never_installed() {
    fn never(_: &InstallRequest<'_>) -> InstallOutcome {
        panic!("must not install")
    }
    let dir = TempDir::new("off");
    let checker = installable(&dir, never);
    checker.set_automatic(false);
    wait_for("the choice to be saved", || checker.load().manual == 1);
    check(&checker);
    assert!(!checker.is_automatic());
    assert_eq!(
        stage(&checker),
        Some(PromptStage::Update),
        "offered, not done"
    );

    let dir = TempDir::new("off-skip");
    let checker = installable(&dir, never);
    let saved = Saved {
        skipped_version: "1.1.0".into(),
        ..Saved::default()
    };
    checker.store(&saved);
    check(&checker);
    assert_eq!(stage(&checker), None);

    let dir = TempDir::new("off-unsigned");
    let (plain, _) = fake(&dir, "1.0.0", FeedAnswer::Release(release("1.1.0")));
    let mut plain = Arc::into_inner(plain).unwrap();
    plain.installer = Some(never);
    let plain = Arc::new(plain);
    check(&plain);
    assert_eq!(stage(&plain), Some(PromptStage::Download));
}

#[test]
fn archives_must_come_from_the_feeds_own_host() {
    let feed = |base: &str| {
        let body = format!(
            r#"{{"name":"S","version":"1.1.0","url":"https://plugins.example/s","record":"r","signature":"ab","download_base":"{base}"}}"#
        );
        parse_release(body.as_bytes(), FEED).unwrap().signature
    };
    assert_eq!(feed("https://plugins.example/file?key="), "ab");
    for elsewhere in [
        "https://evil.example/file?key=",
        "http://plugins.example/",
        "",
    ] {
        assert_eq!(feed(elsewhere), "", "{elsewhere:?}");
    }
}

#[test]
fn a_distinct_update_namespace_keeps_the_host_id_out_of_requests_and_receipts() {
    let (dir, name) = identity(Some("Studio/Sampler"), "legacy.host");
    assert_eq!(name, "Sampler");
    #[cfg(not(miri))]
    assert!(dir.ends_with("Studio/updates"));
    for invalid in ["", "../other", "A/../other", "A/", "/name", "A/x\\y"] {
        assert_eq!(
            identity(Some(invalid), "legacy.host"),
            identity(None, "legacy.host")
        );
    }
}
