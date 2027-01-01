use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use ed25519_dalek::{Signer as _, SigningKey};
use moose_core::updates::{InstallOutcome, InstallRequest, UpdateRelease};
use sha2::Digest as _;

use crate::bundles::Bundle;
#[cfg(any(windows, target_os = "macos"))]
use crate::record::Asset;
use crate::record::{Record, encode_hex};
use crate::{archive, elevate, install_over, swap};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("moose-install-{name}-{}", std::process::id()));
        swap::remove(&path).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn file(&self, path: &str, content: &[u8]) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = swap::remove(&self.0);
    }
}

/// The start of a library this system can load, then `text`.
fn library(text: &str) -> Vec<u8> {
    let own = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    [&own[..4096], text.as_bytes()].concat()
}

fn vst3_binary() -> String {
    let arch = std::env::consts::ARCH;
    if cfg!(windows) {
        format!("SYNTH.vst3/Contents/{arch}-win/SYNTH.vst3")
    } else if cfg!(target_os = "macos") {
        "SYNTH.vst3/Contents/MacOS/SYNTH".into()
    } else {
        format!("SYNTH.vst3/Contents/{arch}-linux/SYNTH.so")
    }
}

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in files {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn record_for(bundle: &str, version: &str, archive: &[u8]) -> String {
    let hash = encode_hex(&sha2::Sha256::digest(archive));
    let size = archive.len();
    ["linux", "macos", "windows"].iter().fold(
        format!("moose-update-1\nbundle {bundle}\nversion {version}\n"),
        |text, system| text + &format!("{system} {hash} {size} synth/{version}/{system}.zip\n"),
    )
}

fn release(record: String, signer: &SigningKey) -> UpdateRelease {
    UpdateRelease {
        version: "2.0.0".into(),
        signature: encode_hex(&signer.sign(record.as_bytes()).to_bytes()),
        record,
        download_base: "https://feed.example/file?key=".into(),
        ..UpdateRelease::default()
    }
}

/// Offers `release` to an installed `SYNTH.clap`; the server holds `served`.
fn offer(folder: &Folder, own: &Path, release: &UpdateRelease, served: &[u8]) -> InstallOutcome {
    let request = InstallRequest {
        release,
        work_dir: &folder.0.join("work"),
        may_ask_permission: false,
    };
    install_over(
        &Bundle::holding(own).unwrap(),
        &request,
        &[key().verifying_key().to_bytes()],
        &|url, to| {
            assert!(
                url.starts_with("https://feed.example/file?key=synth/"),
                "{url}"
            );
            std::fs::write(to, served)
        },
    )
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_signed_release_replaces_every_installed_format() {
    let folder = Folder::new("replaces");
    let vst3 = vst3_binary();
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let old_vst3 = folder.file(&format!("plugins/{vst3}"), b"old");
    let gone = folder.file("plugins/SYNTH.vst3/Contents/Resources/gone.txt", b"old");
    let other = folder.file("plugins/OTHER.clap", b"other");
    let archive = zip(&[
        ("SYNTH.clap", &library("new clap")),
        (&vst3, &library("new vst3")),
    ]);

    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());
    // Asked from inside the VST3, the format with a folder around its binary.
    assert_eq!(
        offer(&folder, &old_vst3, &release, &archive),
        InstallOutcome::Installed
    );

    assert_eq!(std::fs::read(&clap).unwrap(), library("new clap"));
    assert_eq!(std::fs::read(&old_vst3).unwrap(), library("new vst3"));
    assert_eq!(std::fs::read(&other).unwrap(), b"other");
    if !cfg!(windows) {
        assert!(!gone.exists(), "the folder is the new one, not a mix");
    }
    assert_eq!(
        names(&folder.0.join("plugins")),
        ["OTHER.clap", "SYNTH.clap", "SYNTH.vst3"]
    );
    let left = names(&folder.0.join("work"));
    assert_eq!(left.len(), 3, "a receipt per format and the lock: {left:?}");
}

#[test]
fn nothing_changes_unless_the_whole_release_is_right() {
    let folder = Folder::new("refuses");
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let good = zip(&[("SYNTH.clap", &library("new"))]);
    let record = record_for("SYNTH", "2.0.0", &good);
    let signed = |record: &str| release(record.into(), &key());

    let stranger = SigningKey::from_bytes(&[8; 32]);
    let mut edited = signed(&record);
    edited.record = edited.record.replace("synth/", "synth/x");
    let mut tampered = good.clone();
    *tampered.last_mut().unwrap() ^= 1;
    let no_clap = zip(&[("README", b"hello")]);
    let not_a_library = zip(&[("SYNTH.clap", b"<html>not found</html>")]);
    let escaping = zip(&[("../../plugins/SYNTH.clap", &library("evil"))]);

    let failed = [
        ("another key", release(record.clone(), &stranger), &good),
        ("an edited record", edited, &good),
        ("a changed archive", signed(&record), &tampered),
        (
            "an older signed version",
            signed(&record_for("SYNTH", "1.0.0", &good)),
            &good,
        ),
        (
            "no plugin in it",
            signed(&record_for("SYNTH", "2.0.0", &no_clap)),
            &no_clap,
        ),
        (
            "not a library",
            signed(&record_for("SYNTH", "2.0.0", &not_a_library)),
            &not_a_library,
        ),
        (
            "a path out of the archive",
            signed(&record_for("SYNTH", "2.0.0", &escaping)),
            &escaping,
        ),
    ];
    for (what, release, served) in failed {
        assert_eq!(
            offer(&folder, &clap, &release, served),
            InstallOutcome::Failed,
            "{what}"
        );
        assert_eq!(std::fs::read(&clap).unwrap(), b"old", "{what}");
        assert_eq!(names(&folder.0.join("plugins")), ["SYNTH.clap"], "{what}");
    }

    let other_plugin = signed(&record_for("OTHER", "2.0.0", &good));
    assert_eq!(
        offer(&folder, &clap, &other_plugin, &good),
        InstallOutcome::Unsupported
    );
    assert_eq!(std::fs::read(&clap).unwrap(), b"old");
}

#[test]
fn an_archive_that_unpacks_over_its_limit_stops() {
    let folder = Folder::new("limit");
    let archive = folder.file("a.zip", &zip(&[("a", &[0; 600]), ("b", &[0; 600])]));
    assert!(archive::unpack_within(&archive, &folder.0.join("fits"), 1200).is_ok());
    assert!(archive::unpack_within(&archive, &folder.0.join("over"), 1199).is_err());
}

#[cfg(unix)]
#[test]
fn a_linked_plugin_is_left_alone() {
    let folder = Folder::new("linked");
    let built = folder.file("build/SYNTH.clap", b"dev build");
    let link = folder.0.join("clap/SYNTH.clap");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&built, &link).unwrap();
    let archive = zip(&[("SYNTH.clap", &library("new"))]);
    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());

    assert_eq!(
        offer(&folder, &link, &release, &archive),
        InstallOutcome::Unsupported
    );
    assert_eq!(std::fs::read(&built).unwrap(), b"dev build");
    // The host may hand us the link's target instead.
    let resolved = Bundle::holding(&built).unwrap();
    assert!(resolved.is_linked_from(&[folder.0.join("clap")]));
    assert!(!resolved.is_linked_from(&[folder.0.join("build")]));

    // A linked vendor folder leads to a build just the same.
    let plugins = folder.0.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::os::unix::fs::symlink(folder.0.join("build"), plugins.join("Vendor")).unwrap();
    let through = Bundle::holding(&plugins.join("Vendor/SYNTH.clap")).unwrap();
    assert!(through.is_linked_from(std::slice::from_ref(&plugins)));
    assert!(resolved.is_linked_from(std::slice::from_ref(&plugins)));
    // Also in a folder that only the host knows.
    assert!(through.is_linked_from(&[folder.0.join("elsewhere")]));
    // But a plugin folder kept on another disk is the user's own.
    let moved = folder.0.join("moved");
    std::os::unix::fs::symlink(folder.0.join("build"), &moved).unwrap();
    let own = Bundle::holding(&moved.join("SYNTH.clap")).unwrap();
    assert!(!own.is_linked_from(&[moved]));
}

#[cfg(unix)]
#[test]
fn a_protected_folder_asks_first_where_the_system_can() {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = Folder::new("protected");
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let plugins = clap.parent().unwrap();
    let allow = |mode| {
        std::fs::set_permissions(plugins, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    let writable = Bundle::holding(&clap).unwrap().is_writable();
    let archive = zip(&[("SYNTH.clap", &library("new"))]);
    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());
    let outcome = offer(&folder, &clap, &release, &archive);
    allow(0o755);
    if writable {
        return; // running as root
    }
    assert_eq!(
        outcome,
        if elevate::SUPPORTED {
            InstallOutcome::NeedsPermission
        } else {
            InstallOutcome::Unsupported
        }
    );
    assert_eq!(std::fs::read(&clap).unwrap(), b"old");
}

/// The swap would work, but the old bundle could never be deleted.
#[cfg(unix)]
#[test]
fn a_bundle_someone_else_owns_is_protected_too() {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = Folder::new("owned");
    let binary = folder.file(&format!("plugins/{}", vst3_binary()), b"old");
    let inside = binary.parent().unwrap();
    let bundle = Bundle::holding(&binary).unwrap();
    assert!(bundle.is_writable());
    std::fs::set_permissions(inside, std::fs::Permissions::from_mode(0o555)).unwrap();
    let as_root = std::fs::write(inside.join("probe"), b"").is_ok();
    assert_eq!(bundle.is_writable(), as_root);
    std::fs::set_permissions(inside, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Offers `release` with its own state folder, counting downloads.
fn offer_from(
    state: &Path,
    own: &Path,
    release: &UpdateRelease,
    served: &[u8],
    downloads: &AtomicU32,
) -> InstallOutcome {
    let request = InstallRequest {
        release,
        work_dir: state,
        may_ask_permission: false,
    };
    let keys = [key().verifying_key().to_bytes()];
    install_over(&Bundle::holding(own).unwrap(), &request, &keys, &|_, to| {
        downloads.fetch_add(1, Ordering::SeqCst);
        std::fs::write(to, served)
    })
}

#[test]
fn hosts_updating_at_once_share_one_download_or_take_turns() {
    let folder = Folder::new("hosts");
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let archive = zip(&[("SYNTH.clap", &library("new"))]);
    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());
    // Hosts share a state folder, except in a sandbox (never on Windows).
    let sandboxed = if cfg!(unix) {
        &[false, true][..]
    } else {
        &[false]
    };
    for sandboxed in sandboxed {
        for round in 0..25 {
            std::fs::write(&clap, b"old").unwrap();
            let downloads = AtomicU32::new(0);
            std::thread::scope(|scope| {
                let hosts = [0, 1].map(|host| {
                    let host = if *sandboxed { host } else { 0 };
                    let state = folder.0.join(format!("state-{sandboxed}-{round}-{host}"));
                    let (clap, release, archive, downloads) =
                        (&clap, &release, &archive, &downloads);
                    scope.spawn(move || offer_from(&state, clap, release, archive, downloads))
                });
                for host in hosts {
                    assert_eq!(host.join().unwrap(), InstallOutcome::Installed);
                }
            });
            assert_eq!(std::fs::read(&clap).unwrap(), library("new"));
            assert_eq!(names(clap.parent().unwrap()), ["SYNTH.clap"]);
            if !sandboxed {
                assert_eq!(downloads.load(Ordering::SeqCst), 1);
            }
        }
    }
}

#[test]
fn a_release_is_installed_once_per_bundle_and_again_if_it_was_put_back() {
    let folder = Folder::new("once");
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let archive = zip(&[("SYNTH.clap", &library("new"))]);
    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());
    let downloads = AtomicU32::new(0);
    let open = || {
        offer_from(
            &folder.0.join("state"),
            &clap,
            &release,
            &archive,
            &downloads,
        )
    };
    assert_eq!(
        (open(), open()),
        (InstallOutcome::Installed, InstallOutcome::Installed)
    );
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
    std::fs::write(&clap, b"old").unwrap();
    assert_eq!(open(), InstallOutcome::Installed);
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
}

/// The administrator step reports one result for all formats.
#[test]
fn only_formats_the_administrator_step_replaced_count() {
    let folder = Folder::new("elevated");
    let clap = Bundle::holding(&folder.file("SYNTH.clap", b"old")).unwrap();
    let vst3 = Bundle::holding(&folder.file(&vst3_binary(), b"old")).unwrap();
    let both = || vec![clap.clone(), vst3.clone()];
    let replaced = crate::changed_by(both(), |targets| {
        std::fs::write(&targets[0].path, b"new").map_err(|error| {
            crate::error::InstallError::io(
                crate::error::InstallStage::Elevate,
                "write_test",
                &error,
                None,
            )
        })
    });
    assert_eq!(replaced, Ok(vec![clap.clone()]));
    // The release may already be there: the same content in a new file counts.
    let again = crate::changed_by(both(), |targets| {
        let copy = folder.file("copy", b"new");
        std::fs::rename(copy, &targets[0].path).map_err(|error| {
            crate::error::InstallError::io(
                crate::error::InstallStage::Elevate,
                "rename_test",
                &error,
                None,
            )
        })
    });
    assert_eq!(again, Ok(vec![clap.clone()]));
    // The Windows step reports a plugin it did not replace by itself.
    let untouched = crate::changed_by(both(), |_| Ok(()));
    assert_eq!(untouched.is_err(), cfg!(unix));
    assert!(
        crate::changed_by(both(), |_| Err(crate::error::InstallError::cancelled(
            crate::error::InstallStage::Elevate,
            "osascript",
            Some(-128),
        )))
        .is_err()
    );
}

#[test]
fn another_format_that_fails_does_not_fail_the_running_one() {
    let folder = Folder::new("sibling");
    let clap = folder.file("plugins/SYNTH.clap", b"old");
    let vst3 = folder.file(&format!("plugins/{}", vst3_binary()), b"old");
    let archive = zip(&[
        ("SYNTH.clap", &library("new")),
        (&vst3_binary(), b"not a library"),
    ]);
    let release = release(record_for("SYNTH", "2.0.0", &archive), &key());
    assert_eq!(
        offer(&folder, &clap, &release, &archive),
        InstallOutcome::Installed
    );
    assert_eq!(std::fs::read(&clap).unwrap(), library("new"));
    assert_eq!(std::fs::read(&vst3).unwrap(), b"old");
}

/// The way Windows replaces a bundle, which runs anywhere.
#[test]
fn replacing_file_by_file_is_all_or_nothing() {
    let folder = Folder::new("files");
    let live = folder.0.join("SYNTH.vst3");
    let read = |path: &str| std::fs::read(folder.0.join(path)).unwrap();
    folder.file("SYNTH.vst3/Contents/a.txt", b"old a");
    folder.file("SYNTH.vst3/Contents/a.txt.old-0", b"left by an update");
    folder.file("SYNTH.vst3/Contents/win/SYNTH.vst3", b"old");

    folder.file("new/Contents/a.txt", b"new a");
    folder.file("new/Contents/win/SYNTH.vst3", b"new");
    folder.file("new/Contents/extra/b.txt", b"new b");
    swap::replace_files(&live, &folder.0.join("new")).unwrap();
    assert_eq!(read("SYNTH.vst3/Contents/a.txt"), b"new a");
    assert_eq!(read("SYNTH.vst3/Contents/win/SYNTH.vst3"), b"new");
    assert_eq!(read("SYNTH.vst3/Contents/extra/b.txt"), b"new b");
    assert_eq!(names(&live.join("Contents")), ["a.txt", "extra", "win"]);

    // `win` is a folder in the plugin and a file in the update, so one of the two files fails.
    folder.file("bad/Contents/a.txt", b"newer a");
    folder.file("bad/Contents/win/SYNTH.vst3/blocked", b"newer");
    assert!(swap::replace_files(&live, &folder.0.join("bad")).is_err());
    assert_eq!(read("SYNTH.vst3/Contents/a.txt"), b"new a");
    assert_eq!(read("SYNTH.vst3/Contents/win/SYNTH.vst3"), b"new");
    assert_eq!(names(&live.join("Contents")), ["a.txt", "extra", "win"]);
}

#[test]
fn the_running_bundle_is_the_outermost_one() {
    let at = |path: &str| Bundle::holding(Path::new(path)).map(|bundle| bundle.path);
    for (binary, bundle) in [
        ("/p/SYNTH.clap", Some("/p/SYNTH.clap")),
        (
            "/p/SYNTH.vst3/Contents/x86_64-win/SYNTH.vst3",
            Some("/p/SYNTH.vst3"),
        ),
        (
            "/p/SYNTH.vst3/Contents/x86_64-linux/SYNTH.so",
            Some("/p/SYNTH.vst3"),
        ),
        ("/p/SYNTH", None),
    ] {
        assert_eq!(at(binary), bundle.map(PathBuf::from), "{binary}");
    }
}

#[test]
fn a_record_with_an_unsafe_name_or_address_is_refused() {
    let verify = |text: String| {
        let release = release(text, &key());
        Record::verify(
            &release.record,
            &release.signature,
            &[key().verifying_key().to_bytes()],
        )
    };
    let good = record_for("SYNTH", "2.0.0", b"archive");
    assert!(verify(good.clone()).is_ok());
    for (from, to) in [
        ("bundle SYNTH", "bundle ../SYNTH"),
        ("synth/2.0.0", "synth/2.0.0&key=other"),
        ("moose-update-1", "moose-update-2"),
        ("version 2.0.0", "version "),
    ] {
        assert!(verify(good.replace(from, to)).is_err(), "{to}");
    }
}

#[test]
fn a_path_with_quotes_stays_data_in_the_administrator_scripts() {
    let odd = Path::new("/tmp/it's ’; exit 9 #/a.zip");
    let target = Bundle::holding(Path::new("/p/it’s.clap")).unwrap();
    let script = elevate::windows_script(odd, "00", &[target]).unwrap();
    assert!(!script.contains("exit 9") && !script.contains('’'));
    assert_eq!(elevate::base64(b"it's"), "aXQncw==");

    if cfg!(unix) {
        let copy = elevate::macos_script(odd.to_str().unwrap(), "00");
        let quoted = copy
            .split("cp ")
            .nth(1)
            .unwrap()
            .split(" \"$d/a.zip\"")
            .next()
            .unwrap();
        let echoed = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {quoted}")])
            .output()
            .unwrap();
        assert_eq!(echoed.stdout, odd.to_str().unwrap().as_bytes());
    }
}

/// Windows locks the file of a running binary, but lets it be renamed.
#[cfg(windows)]
#[test]
fn a_binary_in_use_is_replaced() {
    use std::process::{Command, Stdio};
    let folder = Folder::new("in-use");
    let live = folder.0.join("SYNTH.vst3");
    let binary = folder.file("SYNTH.vst3/Contents/SYNTH.exe", b"");
    std::fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
    let mut running = Command::new(&binary)
        .args(["--ignored", "--exact", "tests::runs_until_its_input_closes"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Its first output: the binary is loaded.
    let mut first = [0];
    std::io::Read::read_exact(running.stdout.as_mut().unwrap(), &mut first).unwrap();
    assert!(
        std::fs::write(&binary, b"new").is_err(),
        "the file is locked"
    );

    folder.file("new/Contents/SYNTH.exe", b"new");
    swap::replace_files(&live, &folder.0.join("new")).unwrap();
    assert_eq!(std::fs::read(&binary).unwrap(), b"new");
    assert_eq!(
        names(&live.join("Contents")),
        ["SYNTH.exe", "SYNTH.exe.old-0"]
    );

    drop(running.stdin.take());
    running.wait_with_output().unwrap();
    folder.file("newer/Contents/SYNTH.exe", b"newer");
    swap::replace_files(&live, &folder.0.join("newer")).unwrap();
    assert_eq!(names(&live.join("Contents")), ["SYNTH.exe"]);
}

#[cfg(windows)]
#[test]
#[ignore = "the running program of a_binary_in_use_is_replaced"]
fn runs_until_its_input_closes() {
    let _ = std::io::stdin().read_line(&mut String::new());
}

#[cfg(any(windows, target_os = "macos"))]
fn asset_of(archive: &[u8]) -> Asset {
    Asset {
        sha256: sha2::Sha256::digest(archive).into(),
        bytes: archive.len() as u64,
        key: "synth.zip".into(),
    }
}

/// Windows shows no prompt when an administrator's shell asks, so this runs the whole step.
#[cfg(windows)]
#[test]
#[ignore = "needs an administrator's shell; CI runs it"]
fn the_administrator_step_installs_on_windows() {
    let folder = Folder::new("administrator");
    let clap = folder.file("SYNTH.clap", b"old");
    let vst3 = folder.file(&vst3_binary(), b"old");
    let targets = [&clap, &vst3].map(|binary| Bundle::holding(binary).unwrap());
    let archive = zip(&[("SYNTH.clap", b"new"), (&vst3_binary(), b"new")]);
    let file = folder.file("work/it's new.zip", &archive);
    let contents = || [&clap, &vst3].map(|binary| std::fs::read(binary).unwrap());

    assert!(elevate::install(&file, &asset_of(b"another"), &targets).is_err());
    assert_eq!(contents(), [b"old", b"old"]);
    elevate::install(&file, &asset_of(&archive), &targets).unwrap();
    assert_eq!(contents(), [b"new", b"new"]);
}

/// Everything after the password prompt: the package goes into the system's plugin folder.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs sudo without a password; CI runs it"]
fn the_administrator_step_installs_on_macos() {
    use std::process::Command;
    const PLUGINS: &str = "/Library/Audio/Plug-Ins/CLAP";
    let folder = Folder::new("administrator");
    let name = format!("moose-install-test-{}.clap", std::process::id());
    let installed = Path::new(PLUGINS).join(&name);
    folder.file(&format!("root/{name}"), b"new");
    let package = folder.0.join("SYNTH.pkg");
    let built = Command::new("pkgbuild")
        .args(["--identifier", "example.moose-install-test"])
        .args([
            "--version",
            "2.0.0",
            "--install-location",
            PLUGINS,
            "--root",
        ])
        .args([&folder.0.join("root"), &package])
        .status();
    assert!(built.unwrap().success());
    let archive = zip(&[("SYNTH.pkg", &std::fs::read(&package).unwrap())]);
    let file = folder.file("work/it's new.zip", &archive);
    let step = |asset: &Asset| {
        let script = elevate::macos_script(file.to_str().unwrap(), &encode_hex(&asset.sha256));
        let run = Command::new("sudo")
            .args(["-n", "sh", "-c", &script])
            .status();
        run.unwrap().success()
    };

    assert!(!step(&asset_of(b"another")));
    assert!(!installed.exists());
    let worked = step(&asset_of(&archive));
    // Over the same version, the package still puts a new file there.
    let first = crate::file_id(&installed);
    let again = step(&asset_of(&archive));
    let second = crate::file_id(&installed);
    let content = std::fs::read(&installed);
    let _ = Command::new("sudo")
        .args(["-n", "rm", "-f"])
        .arg(&installed)
        .status();
    assert!(worked && again);
    assert_ne!(first, second);
    assert_eq!(content.unwrap(), b"new");
}

#[test]
fn installer_error_formatting_preserves_stage_raw_os_error_and_rollback_without_paths() {
    use crate::error::{InstallError, InstallStage, RollbackStatus};

    // Simulated Windows OS error 183 (ERROR_ALREADY_EXISTS) during VST3 file swap with ok rollback.
    let err_183 = std::io::Error::from_raw_os_error(183);
    let swap_err = InstallError::io(
        InstallStage::Swap,
        "rename_staged_to_live",
        &err_183,
        Some("file"),
    )
    .with_rollback(Some(RollbackStatus::Ok));
    assert_eq!(swap_err.stage(), InstallStage::Swap);
    assert_eq!(swap_err.raw_os_error(), Some(183));
    let formatted = swap_err.for_bundle("/Users/alice/Library/Audio/Plug-Ins/VST3/SYNTH.vst3");
    assert!(formatted.starts_with("SYNTH.vst3: "), "{formatted}");
    assert!(formatted.contains("stage=swap"), "{formatted}");
    assert!(
        formatted.contains("op=rename_staged_to_live"),
        "{formatted}"
    );
    assert!(formatted.contains("os_error=183"), "{formatted}");
    assert!(formatted.contains("shape=file"), "{formatted}");
    assert!(formatted.contains("rollback=ok"), "{formatted}");
    assert!(
        !formatted.contains("alice") && !formatted.contains("Library"),
        "bundle prefix must never leak directory path: {formatted}"
    );

    // Rollback failure preserves both primary error and rollback stage + OS code.
    let rb_io = std::io::Error::from_raw_os_error(5);
    let backup_err = InstallError::io(
        InstallStage::Backup,
        "rename_live_to_old",
        &err_183,
        Some("dir"),
    )
    .with_rollback(Some(RollbackStatus::failed(&rb_io)));
    let rb_text = backup_err.to_string();
    assert!(rb_text.contains("stage=backup"), "{rb_text}");
    assert!(rb_text.contains("os_error=183"), "{rb_text}");
    assert!(rb_text.contains("stage=rollback"), "{rb_text}");
    assert!(rb_text.contains("rollback=failed"), "{rb_text}");
    assert!(rb_text.contains("rollback_os_error=5"), "{rb_text}");

    // Unpack and verify stages stay distinct in real operations.
    let folder = Folder::new("stage-errors");
    let bad_zip = folder.file("bad.zip", b"not a zip");
    let unpack_err = archive::unpack(&bad_zip, &folder.0.join("out")).unwrap_err();
    assert_eq!(unpack_err.stage(), InstallStage::Unpack);
    assert!(unpack_err.to_string().contains("stage=unpack"));

    let live = folder.0.join("SYNTH.vst3");
    folder.file("SYNTH.vst3/Contents/a.txt", b"old a");
    folder.file("SYNTH.vst3/Contents/win/SYNTH.vst3", b"old");
    folder.file("bad/Contents/a.txt", b"new a");
    folder.file("bad/Contents/win/SYNTH.vst3/blocked", b"new");
    let replace_err = swap::replace_files(&live, &folder.0.join("bad")).unwrap_err();
    assert_eq!(replace_err.stage(), InstallStage::Swap);
    assert!(
        replace_err.raw_os_error().is_some(),
        "real OS error code must be preserved: {replace_err}"
    );
    let replace_text = replace_err.to_string();
    assert!(replace_text.contains("stage=swap"), "{replace_text}");
    assert!(replace_text.contains("os_error="), "{replace_text}");
    assert!(
        !replace_text.contains(&folder.0.to_string_lossy().to_string()),
        "swap error must not leak temp/user path: {replace_text}"
    );

    // Backup stage failure in two-step exchange when `live` does not exist.
    let missing_live = folder.0.join("missing.clap");
    let staged = folder.file("staged.clap", b"new");
    let backup_fail = swap::exchange_in_two(&missing_live, &staged).unwrap_err();
    assert_eq!(backup_fail.stage(), InstallStage::Backup);
    assert!(backup_fail.raw_os_error().is_some());
    assert!(backup_fail.to_string().contains("stage=backup"));
}

#[test]
fn telemetry_sanitizer_strips_user_paths_and_emails_while_keeping_codes() {
    use crate::error::sanitize_telemetry_text;

    let cases = [
        (
            "cp: /Users/Alice Smith/Library/Application Support/Vendor/archive.zip: Permission denied (1)",
            &[
                "Alice",
                "Smith",
                "Library",
                "Application Support",
                "archive.zip",
            ][..],
            &["Permission denied", "(1)"][..],
        ),
        (
            "open '/home/bob/.cache/plugin/work/a.zip' failed for bob@example.com",
            &["bob", ".cache", "example.com"][..],
            &["<path>", "<email>"][..],
        ),
        (
            r"Move-Item : Cannot create C:\Users\Carol\AppData\Local\Temp\SYNTH.vst3\x.dll (os error 183)",
            &["Carol", "AppData", "SYNTH.vst3"][..],
            &["183", "<path>"][..],
        ),
        (
            r"Error replacing C:\Program Files\Common Files\VST3\Vendor Plugin.vst3: Access denied",
            &["Program Files", "Common Files", "Vendor"][..],
            &["Access denied", "<path>"][..],
        ),
        (
            r"failed reading \\fileserver\studio\plugins\SYNTH.clap and ~/Desktop/file.zip and file:///Users/dave/a.pkg",
            &["fileserver", "studio", "Desktop", "dave"][..],
            &["<path>"][..],
        ),
        (
            "cp: /Users/O'Connor/Library/private.pkg: Permission denied (1)",
            &["O'Connor", "Connor", "Library", "private.pkg"][..],
            &["Permission denied", "(1)", "<path>"][..],
        ),
        (
            r"Move-Item : C:\Users\O'Connor\AppData\Local\secret.vst3: Access denied (5)",
            &["O'Connor", "Connor", "AppData", "secret.vst3"][..],
            &["Access denied", "(5)", "<path>"][..],
        ),
        (
            "open '/Users/O'Connor/Library/private.pkg' failed",
            &["O'Connor", "Connor", "Library", "private.pkg"][..],
            &["<path>", "failed"][..],
        ),
    ];

    for (raw, forbidden, expected) in cases {
        let clean = sanitize_telemetry_text(raw);
        for bad in forbidden {
            assert!(
                !clean.contains(bad),
                "sanitized text leaked `{bad}`: {clean:?} (from {raw:?})"
            );
        }
        for good in expected {
            assert!(
                clean.contains(good),
                "sanitized text lost `{good}`: {clean:?} (from {raw:?})"
            );
        }
    }
}

#[test]
fn macos_and_windows_elevation_cancel_detection_distinguishes_cancel_from_failure() {
    use crate::error::InstallStage;

    // English macOS osascript user cancellation (-128).
    let en_cancel = elevate::classify_macos_failure(
        Some(1),
        b"35:98: execution error: User canceled. (-128)\n",
    );
    assert!(en_cancel.is_cancelled());
    assert_eq!(en_cancel.stage(), InstallStage::Elevate);
    let en_text = en_cancel.to_string();
    assert!(en_text.contains("outcome=cancelled"), "{en_text}");
    assert!(en_text.contains("code=-128"), "{en_text}");

    // Localized macOS osascript user cancellation still carries (-128).
    let de_cancel = elevate::classify_macos_failure(
        Some(1),
        "35:98: execution error: Benutzerabbruch. (-128)\n".as_bytes(),
    );
    assert!(de_cancel.is_cancelled());

    // Genuine macOS installer failure is NOT misclassified as cancelled, and emits only
    // allow-listed tokens/codes (zero user paths or arbitrary stderr echoed back).
    let pkg_fail = elevate::classify_macos_failure(
        Some(1),
        b"execution error: installer: Error - /Users/O'Connor/Library/private.pkg failed with exit (1)\n",
    );
    assert!(!pkg_fail.is_cancelled());
    assert_eq!(pkg_fail.stage(), InstallStage::Elevate);
    let pkg_text = pkg_fail.to_string();
    assert!(pkg_text.contains("stage=elevate"), "{pkg_text}");
    assert!(pkg_text.contains("tool=osascript"), "{pkg_text}");
    assert!(pkg_text.contains("exit=1"), "{pkg_text}");
    assert!(pkg_text.contains("reason=installer_failed"), "{pkg_text}");
    assert!(pkg_text.contains("code=1"), "{pkg_text}");
    assert!(
        !pkg_text.contains("Connor") && !pkg_text.contains("private.pkg"),
        "process telemetry must never echo raw paths: {pkg_text}"
    );

    // Non-`-128` stderr containing the substring "user canceled" MUST NOT be misclassified
    // as user cancellation!
    for non_cancel_stderr in [
        &b"35:98: execution error: installer: user canceled preflight check (1)\n"[..],
        &b"35:98: execution error: User canceled. (-128) followed by cleanup failure (2)\n"[..],
        &b"execution error: user canceled without trailing code\n"[..],
        &b"35:98: execution error: User cancelled helper (-1708)\n"[..],
    ] {
        let err = elevate::classify_macos_failure(Some(1), non_cancel_stderr);
        assert!(
            !err.is_cancelled(),
            "non-(-128) stderr must not be misclassified as cancelled: {err}"
        );
    }

    // Windows UAC cancellation (1223) vs real failure.
    let win_cancel = elevate::classify_windows_failure(
        Some(1),
        b"Start-Process : This command cannot be run due to the error: The operation was canceled by the user.\n",
    );
    assert!(win_cancel.is_cancelled());
    assert_eq!(win_cancel.stage(), InstallStage::Elevate);

    let win_fail = elevate::classify_windows_failure(
        Some(183),
        br"Cannot create C:\Users\O'Connor\AppData\Local\secret.vst3 because it already exists",
    );
    assert!(!win_fail.is_cancelled());
    let win_text = win_fail.to_string();
    assert!(win_text.contains("exit=183"), "{win_text}");
    assert!(win_text.contains("reason=already_exists"), "{win_text}");
    assert!(
        !win_text.contains("Connor") && !win_text.contains("secret.vst3"),
        "{win_text}"
    );
}

#[test]
fn verify_and_zip_unpack_preserve_raw_os_error_codes() {
    use crate::error::InstallStage;
    use crate::record::Asset;

    let folder = Folder::new("os-error-preserve");
    let missing = folder.0.join("does-not-exist.zip");
    let asset = Asset {
        sha256: [0; 32],
        bytes: 42,
        key: "synth.zip".into(),
    };

    // Verification open failure preserves raw OS error code and stage=verify.
    let verify_err = asset.check(&missing).unwrap_err();
    assert_eq!(verify_err.stage(), InstallStage::Verify);
    assert!(
        verify_err.raw_os_error().is_some(),
        "verification open failure must preserve raw OS error code: {verify_err}"
    );
    let verify_text = verify_err.to_string();
    assert!(verify_text.contains("stage=verify"), "{verify_text}");
    assert!(verify_text.contains("op=open_download"), "{verify_text}");
    assert!(verify_text.contains("os_error="), "{verify_text}");
    assert!(
        !verify_text.contains(&folder.0.to_string_lossy().to_string()),
        "verify error must not leak path: {verify_text}"
    );

    // Reading a directory as a file exercises read_download / open_download IO error preservation.
    let dir_as_file = folder.0.join("a-dir");
    std::fs::create_dir_all(&dir_as_file).unwrap();
    let dir_err = asset.check(&dir_as_file).unwrap_err();
    assert_eq!(dir_err.stage(), InstallStage::Verify);
    assert!(dir_err.raw_os_error().is_some());

    // ZipError::Io preserves raw OS error code end-to-end under stage=unpack.
    let zip_io = archive::zip_error(
        "read_zip_entry",
        zip::result::ZipError::Io(std::io::Error::from_raw_os_error(183)),
    );
    assert_eq!(zip_io.stage(), InstallStage::Unpack);
    assert_eq!(zip_io.raw_os_error(), Some(183));
    let zip_text = zip_io.to_string();
    assert!(zip_text.contains("stage=unpack"), "{zip_text}");
    assert!(zip_text.contains("op=read_zip_entry"), "{zip_text}");
    assert!(zip_text.contains("os_error=183"), "{zip_text}");
}

#[test]
fn cancelled_elevation_returns_needs_permission_without_error_report_while_failure_reports() {
    use moose_core::HostFormat;
    use moose_core::diagnostics::{
        ReportKind, SessionGuard, SessionInfo, flush_diagnostics, take_pending_crash_reports_in,
        with_active_session,
    };

    use crate::error::{InstallError, InstallStage};

    let folder = Folder::new("cancel-telemetry");
    let clap = folder.file("plugins/CancelProbe.clap", b"old");
    let own = Bundle::holding(&clap).unwrap();
    let diag_dir = folder.0.join("diag");
    let plugin_id = "com.example.install.cancel";
    let guard = SessionGuard::begin_in(
        &diag_dir,
        SessionInfo {
            plugin_id: plugin_id.to_owned(),
            plugin_name: "Synth".to_owned(),
            plugin_version: "1.0.0".to_owned(),
            git_sha: "test-sha".to_owned(),
            format: HostFormat::Au,
            host_name: "LUNA".to_owned(),
        },
    );
    let handle = guard.handle();

    // User cancellation must return NeedsPermission and record only a breadcrumb (no error report).
    let cancelled =
        elevate::classify_macos_failure(Some(1), b"execution error: User canceled. (-128)\n");
    let cancel_outcome =
        with_active_session(&handle, || crate::finish_install(&own, Err(cancelled)));
    assert_eq!(cancel_outcome, InstallOutcome::NeedsPermission);
    assert!(flush_diagnostics());
    // Installs that other tests run at the same time report into this session too.
    let own_errors = || {
        take_pending_crash_reports_in(&diag_dir, plugin_id)
            .into_iter()
            .filter(|p| p.report.kind == ReportKind::Error)
            .flat_map(|p| p.report.breadcrumbs)
            .filter(|b| {
                b.milestone == "error:updates.install" && b.detail.contains("CancelProbe.clap:")
            })
            .collect::<Vec<_>>()
    };
    assert!(
        own_errors().is_empty(),
        "user-cancelled elevation must not emit an error report"
    );
    assert!(
        handle
            .snapshot()
            .breadcrumbs
            .iter()
            .any(|b| b.milestone == "updates.install" && b.detail.contains("outcome=cancelled")),
        "cancellation breadcrumb must be preserved"
    );

    // Real swap failure emits an error report with stage and raw OS error code (and zero paths).
    let err_183 = std::io::Error::from_raw_os_error(183);
    let swap_err = InstallError::io(
        InstallStage::Swap,
        "rename_staged_to_live",
        &err_183,
        Some("file"),
    );
    let fail_outcome = with_active_session(&handle, || crate::finish_install(&own, Err(swap_err)));
    assert_eq!(fail_outcome, InstallOutcome::Failed);
    assert!(flush_diagnostics());
    let errors = own_errors();
    let err_crumb = errors
        .first()
        .expect("real installer failure must emit an error report");
    assert!(
        err_crumb.detail.contains("stage=swap"),
        "{}",
        err_crumb.detail
    );
    assert!(
        err_crumb.detail.contains("os_error=183"),
        "{}",
        err_crumb.detail
    );
    assert!(
        !err_crumb
            .detail
            .contains(&folder.0.to_string_lossy().to_string()),
        "error report must not leak filesystem path: {}",
        err_crumb.detail
    );

    drop(guard);
}
