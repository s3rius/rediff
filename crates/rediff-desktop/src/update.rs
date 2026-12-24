//! The update check and the guided install: the running version
//! against the newest GitHub release of `s3rius/rediff`, and — when
//! the install site is the app's own to write — the replacement of the
//! app in place.
//!
//! The check asks GitHub's public API for the latest release (no
//! credential: the repository is public and one call a day needs no
//! token) and compares its tag against the version `build.rs` stamped
//! into the binary. The answer caches under the app's cache directory
//! for a day, so the startup check costs at most one API call per day;
//! the About page's button checks on the spot, cache or no cache.
//!
//! The install is guided, never silent. An update is replaced only
//! where the app itself may write: the `AppImage` file (`$APPIMAGE`), a
//! binary in a user-writable directory, a macOS bundle whose folder is
//! writable, a Windows exe whose directory is writable. A
//! package-managed install — AUR/pacman, a system prefix the user
//! cannot write — is left entirely alone: the notification points at
//! the release page and the package manager stays the one that
//! updates. The running process is never killed or restarted by an
//! update: every replacement lands beside the running app, staged as a
//! `.new` file renamed over the target in one step, and the restart is
//! the user's. What a replacement leaves behind — the Windows exe's
//! `.old` and the macOS bundle's `.old` sibling — is removed at the
//! next start, by [`cleanup_stale_replacements`].
//!
//! The checks and installs run on threads of their own, each with a
//! small runtime — the same shape the GitHub sign-in rides — so neither
//! the UI thread nor the review worker ever blocks on a network call or
//! a file swap. The answers ride oneshot channels back to whoever
//! started them.

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use futures::channel::oneshot;
use serde::{Deserialize, Serialize};

/// The repository the check reads and the install updates: rediff's
/// own.
const REPO_API_URL: &str = "https://api.github.com/repos/s3rius/rediff/releases/latest";
/// How long a cached check stands before the next one goes to the
/// wire. A day: the startup check then costs at most one API call per
/// day, well inside GitHub's unauthenticated rate limit.
const CACHE_TTL: Duration = Duration::from_hours(24);
/// The download's ceiling — the same reasoning as the LSP
/// auto-download's: generous enough for a slow link to finish a large
/// release asset, bounded enough that a hung connection cannot pin the
/// thread forever.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(15);

/// The running app's version — the stamp `build.rs` emits: the release
/// tag in CI, the workspace version for plain builds.
#[must_use]
pub const fn current_version() -> &'static str {
    env!("REDIFF_VERSION")
}

// ----------------------------------------------------------------------
// Versions
// ----------------------------------------------------------------------

/// A version as its dot-separated numeric core plus the pre-release
/// spelling that may follow a `-`: `0.2.0` parses to the core
/// `[0, 2, 0]` and no pre-release, `v0.2.0-rc1` to the same core and
/// `rc1` (the leading `v` is the tag's, not the version's). A
/// non-numeric core component counts as zero — the tags are `X.Y.Z`,
/// and a malformed one must not crash the check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    core: Vec<u64>,
    /// The pre-release spelling (`rc1`), `None` for a plain release.
    pre: Option<String>,
}

impl Version {
    /// Parse a version spelling — a tag (`v0.2.0`, `0.2.0`) or the
    /// app's own version stamp alike.
    fn parse(spelling: &str) -> Self {
        let spelling = spelling.strip_prefix(['v', 'V']).unwrap_or(spelling);
        let (core, pre) = match spelling.split_once('-') {
            Some((core, pre)) => (core, Some(pre.to_owned())),
            None => (spelling, None),
        };
        let core = core
            .split('.')
            .map(|component| component.parse().unwrap_or(0))
            .collect();
        Self { core, pre }
    }

    /// Whether `self` is newer than `other`: the numeric cores decide,
    /// compared component-wise with the shorter version padded by
    /// zeros (`0.2` equals `0.2.0`, trailing zeros carry no weight).
    /// At equal cores a plain release beats the pre-release it follows;
    /// two pre-releases compare equal — rediff ships no pre-releases,
    /// and ordering `rc1` against `beta` by string is no ordering at
    /// all.
    fn is_newer_than(&self, other: &Self) -> bool {
        match trimmed_core(&self.core).cmp(trimmed_core(&other.core)) {
            std::cmp::Ordering::Equal => self.pre.is_none() && other.pre.is_some(),
            ordering => ordering == std::cmp::Ordering::Greater,
        }
    }
}

/// The core without its trailing zeros: `0.2.0` and `0.2` both trim to
/// `[0, 2]`, so the component-wise comparison weighs them equal.
fn trimmed_core(core: &[u64]) -> &[u64] {
    let end = core
        .iter()
        .rposition(|&component| component != 0)
        .map_or(0, |last| last + 1);
    &core[..end]
}

// ----------------------------------------------------------------------
// The check
// ----------------------------------------------------------------------

/// What one check concluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckOutcome {
    /// The running version is the latest — or newer.
    UpToDate,
    /// A newer release stands: its tag, and the release page's URL.
    Available { latest: String, release_url: String },
}

/// The cache file's shape: the check's moment and its answer.
#[derive(Debug, Serialize, Deserialize)]
struct CachedCheck {
    checked_at_unix: i64,
    outcome: CheckOutcome,
}

/// The cache file under `dirs::cache_dir()/rediff-desktop/`, `None`
/// where the platform offers no cache directory.
fn cache_path() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("update-check.json"))
}

/// The cached check, `None` when nothing readable stands or the answer
/// is older than [`CACHE_TTL`] — or the clock runs backwards past the
/// stored moment (a reset clock reads as stale, never as forever
/// fresh).
fn load_cached_check() -> Option<CheckOutcome> {
    load_cached_check_at(cache_path()?.as_path())
}

/// [`load_cached_check`] at `path`.
fn load_cached_check_at(path: &Path) -> Option<CheckOutcome> {
    let raw = fs::read_to_string(path).ok()?;
    let cached: CachedCheck = serde_json::from_str(&raw).ok()?;
    // The elapsed time since the check: a stored moment in the future
    // (the clock moved back) fails the subtraction and reads as stale
    // rather than forever fresh.
    let elapsed = crate::github_auth::unix_now().checked_sub(cached.checked_at_unix)?;
    let ttl = i64::try_from(CACHE_TTL.as_secs()).unwrap_or(i64::MAX);
    (elapsed >= 0 && elapsed <= ttl).then_some(cached.outcome)
}

/// Store `outcome` as the cached check, replacing whatever stood. Best
/// effort by contract — like the recents store — a failure is logged,
/// never raised: the check's answer stands in memory either way.
fn store_check(outcome: &CheckOutcome) {
    let Some(path) = cache_path() else {
        return;
    };
    store_check_at(&path, outcome);
}

/// [`store_check`] at `path`: the directory is created on the way.
fn store_check_at(path: &Path, outcome: &CheckOutcome) {
    let Some(dir) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the update-check directory could not be created: {err}");
        return;
    }
    let cached = CachedCheck {
        checked_at_unix: crate::github_auth::unix_now(),
        outcome: outcome.clone(),
    };
    match serde_json::to_string_pretty(&cached) {
        Ok(raw) => {
            if let Err(err) = fs::write(path, raw) {
                tracing::warn!("the update-check file could not be written: {err}");
            }
        }
        Err(err) => tracing::warn!("the update-check answer could not be serialized: {err}"),
    }
}

/// One release as the check and the install read it: the tag, the
/// release page's URL, and the assets' names with their download URLs.
#[derive(Debug)]
struct Release {
    tag: String,
    url: String,
    assets: Vec<Asset>,
}

/// One downloadable asset of a release.
#[derive(Debug)]
struct Asset {
    name: String,
    download_url: String,
}

/// The API's release shape — the two fields the check reads plus the
/// assets it installs from.
#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

/// The API's asset shape: the name and the browser's download URL.
#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
}

/// The newest release off GitHub's API — unauthenticated, the
/// repository being public, the call riding octocrab over the
/// workspace's reqwest stack. A failure — network, status, or a shape
/// GitHub did not send — names itself.
async fn fetch_latest_release() -> Result<Release, String> {
    let user_agent = concat!("rediff-desktop/", env!("CARGO_PKG_VERSION")).to_owned();
    let client = reqwest::Client::builder()
        .user_agent(&user_agent)
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|err| format!("cannot build the update-check client: {err}"))?;
    // The check is one ask bounded by the timeout: a retry would
    // multiply that bound on a hung connection, so none stands. The
    // user agent and the accept ride octocrab's headers — the ones
    // that reach the wire.
    let octo = octocrab::Octocrab::builder()
        .add_header(reqwest::header::USER_AGENT, user_agent)
        .add_header(
            reqwest::header::ACCEPT,
            "application/vnd.github+json".to_owned(),
        )
        .add_retry_config(octocrab::service::middleware::retry::RetryConfig::None)
        .build_with_reqwest(client)
        .map_err(|err| format!("cannot build the update-check client: {err}"))?;
    let release: ApiRelease = octo
        .get(REPO_API_URL, None::<&()>)
        .await
        .map_err(|err| update_error(&err))?;
    Ok(Release {
        tag: release.tag_name,
        url: release.html_url,
        assets: release
            .assets
            .into_iter()
            .map(|asset| Asset {
                name: asset.name,
                download_url: asset.browser_download_url,
            })
            .collect(),
    })
}

/// The update check's octocrab failure in the check's own words: a
/// transport failure says it could not reach, a status names itself,
/// and an answer that will not read carries no release.
fn update_error(err: &octocrab::Error) -> String {
    match err {
        octocrab::Error::GitHub { source, .. } => {
            format!("the GitHub API returned {}", source.status_code)
        }
        octocrab::Error::Reqwest { source, .. } => {
            format!("cannot reach the GitHub API: {source}")
        }
        octocrab::Error::Hyper { source, .. } => {
            format!("cannot reach the GitHub API: {source}")
        }
        octocrab::Error::Json { source, .. } => {
            format!("the GitHub API's answer carries no release: {source}")
        }
        octocrab::Error::Serde { source, .. } => {
            format!("the GitHub API's answer carries no release: {source}")
        }
        other => format!("the GitHub API call failed: {other}"),
    }
}

/// One check: the cached answer when [`allow_cache`] and one stands
/// within its day, otherwise the wire's — the fresh answer replaces
/// the cache either way. The comparison is against the version this
/// binary was stamped with.
pub async fn check(allow_cache: bool) -> Result<CheckOutcome, String> {
    if allow_cache && let Some(outcome) = load_cached_check() {
        return Ok(outcome);
    }
    let release = fetch_latest_release().await?;
    let outcome = classify(current_version(), &release.tag, &release.url);
    store_check(&outcome);
    Ok(outcome)
}

/// The check's verdict on a release tag against the running version:
/// a newer tag is an available update, anything else — equal, older,
/// or a spelling that parses to nothing newer — stands at up to date.
fn classify(current: &str, tag: &str, release_url: &str) -> CheckOutcome {
    if Version::parse(tag).is_newer_than(&Version::parse(current)) {
        CheckOutcome::Available {
            latest: tag.to_owned(),
            release_url: release_url.to_owned(),
        }
    } else {
        CheckOutcome::UpToDate
    }
}

/// Start one check on a thread of its own — the wire call and the
/// cache's file work stay off the UI thread — and hand the answer back
/// over the receiver. A dropped receiver ends the attempt with it.
pub fn start_check(allow_cache: bool) -> oneshot::Receiver<Result<CheckOutcome, String>> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("rediff-update-check".to_owned())
        .spawn(move || {
            let outcome = check_runtime().map_or_else(
                || Err("the update check cannot start its runtime".to_owned()),
                |runtime| runtime.block_on(check(allow_cache)),
            );
            // A dropped receiver means the app went away mid-flight —
            // the answer has nowhere to land, and the thread is done.
            let _ = tx.send(outcome);
        })
        .expect("the update-check thread spawns");
    rx
}

/// A current-thread runtime with every driver for the update thread —
/// the same shape the GitHub sign-in builds, minus its queue.
fn check_runtime() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Some(runtime),
        Err(err) => {
            tracing::error!("the update-check thread cannot start its runtime: {err}");
            None
        }
    }
}

// ----------------------------------------------------------------------
// The view state the About page shows
// ----------------------------------------------------------------------

/// The update section's state on the About page: what the page shows
/// between checks and installs. [`UpdateView::Available`] carries the
/// install target read once at the transition — the render itself
/// never touches the disk.
#[derive(Clone)]
pub enum UpdateView {
    /// No check has run from the page yet.
    Idle,
    /// A check is on its way.
    Checking,
    /// The running version is the latest.
    UpToDate,
    /// A newer release stands: its tag, the release page's URL, and
    /// where an install would land.
    Available {
        latest: String,
        release_url: String,
        target: InstallTarget,
    },
    /// An install is on its way, for the given tag.
    Installing { latest: String },
    /// An install landed: the version now standing beside the running
    /// app, which the restart will pick up.
    Installed { version: String },
    /// The check or the install failed; the message names why.
    Failed(String),
}

// ----------------------------------------------------------------------
// The install target
// ----------------------------------------------------------------------

/// Where an update would land, and whether the app may write there at
/// all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// The `AppImage` file itself (`$APPIMAGE`): replaced whole.
    AppImage(PathBuf),
    /// A bare binary in a user-writable directory — a tarball install
    /// or a build tree: the file is replaced.
    Binary(PathBuf),
    /// A macOS `.app` bundle whose folder is writable: the whole
    /// bundle is swapped.
    Bundle(PathBuf),
    /// A Windows exe whose directory is writable: the file is
    /// replaced.
    Exe(PathBuf),
    /// The install site is not the app's to write — a package manager
    /// owns it (AUR/pacman, a system prefix), or the app cannot even
    /// find itself: the update stays a notification, never a
    /// self-modification.
    Managed,
}

/// The install target of the running app, read off where it stands:
/// the `AppImage` file when the runtime points at one, the enclosing
/// bundle when the binary stands in a macOS bundle's shape, the bare
/// binary or exe elsewhere — each only when its install site is
/// writable, [`InstallTarget::Managed`] otherwise. The shapes are read
/// at runtime, not by `cfg`: every platform compiles every branch, and
/// a shape that cannot stand on this OS simply never matches.
#[must_use]
pub fn install_target() -> InstallTarget {
    let Ok(exe) = std::env::current_exe() else {
        // The app cannot even find itself: nothing may be replaced.
        return InstallTarget::Managed;
    };

    // An AppImage run: the runtime names the file itself, and that is
    // the replacement target.
    if let Ok(appimage) = std::env::var("APPIMAGE") {
        let appimage = PathBuf::from(appimage);
        if appimage.is_file() && dir_writable(parent_of(&appimage)) {
            return InstallTarget::AppImage(appimage);
        }
    }

    // The bundle shape — `<x>.app/Contents/MacOS/<exe>`: a running
    // bundle swap needs the bundle's folder writable.
    if let Some(bundle) = enclosing_bundle(&exe) {
        return if dir_writable(parent_of(&bundle)) {
            InstallTarget::Bundle(bundle)
        } else {
            InstallTarget::Managed
        };
    }

    // A bare binary: the directory's writability decides between a
    // replacement and a hands-off notification.
    let dir = parent_of(&exe);
    if !dir_writable(dir) {
        return InstallTarget::Managed;
    }
    if std::env::consts::OS == "windows" {
        InstallTarget::Exe(exe)
    } else {
        InstallTarget::Binary(exe)
    }
}

/// The path's parent, or the path itself when it has none (the
/// filesystem root) — the directory a sibling `.new` file would stage
/// in.
fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(path)
}

/// The `.app` bundle enclosing `exe` — `exe` standing at
/// `<bundle>/Contents/MacOS/<name>` — or `None` when the binary runs
/// bare. Pure path shape: it matches on every platform, and only a
/// macOS-style layout ever stands inside one.
fn enclosing_bundle(exe: &Path) -> Option<PathBuf> {
    let binary_dir = exe.parent()?;
    if binary_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let bundle = binary_dir.parent()?;
    bundle
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        })
        .map(|_| bundle.to_path_buf())
}

/// Whether `dir` accepts a new file from this process — the
/// writability test every replace path runs before it touches
/// anything. A probe file created and removed is the honest check:
/// permission bits alone lie (group writes, ACLs, mount flags).
fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".rediff-write-probe-{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

// ----------------------------------------------------------------------
// The install
// ----------------------------------------------------------------------

/// The suffix an install target installs from — the release workflow's
/// asset names are `rediff-desktop-<tag><suffix>` — `None` for a
/// managed target. The linux releases are x86_64-only: an aarch64
/// linux finds nothing here, and its install stays a notification.
fn asset_suffix(target: &InstallTarget, arch: &str) -> Option<&'static str> {
    match target {
        InstallTarget::AppImage(_) if arch == "x86_64" => Some("-x86_64.AppImage"),
        InstallTarget::Binary(_) if arch == "x86_64" => Some("-x86_64.tar.gz"),
        InstallTarget::Bundle(_) => Some("-apple-darwin.zip"),
        InstallTarget::Exe(_) if arch == "x86_64" => Some("-windows.zip"),
        _ => None,
    }
}

/// The asset this platform installs from, `None` when the target is
/// managed or the release carries nothing for it. The exact name —
/// pinned by the tag — is found first; the suffix alone is the
/// fallback, for a release whose assets spell the tag differently.
fn select_asset<'a>(release: &'a Release, target: &InstallTarget) -> Option<&'a Asset> {
    let suffix = asset_suffix(target, std::env::consts::ARCH)?;
    let exact = format!("rediff-desktop-{}{suffix}", release.tag);
    release
        .assets
        .iter()
        .find(|asset| asset.name == exact)
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|asset| asset.name.ends_with(suffix))
        })
}

/// Install the update tagged `latest`: fetch the release (its assets
/// are what install), pick the platform's asset, download it, and
/// replace the app where the target says. The `Ok` answer names the
/// installed version for the toast; every failure names itself.
pub async fn install(latest: &str) -> Result<String, String> {
    let target = install_target();
    if target == InstallTarget::Managed {
        return Err(
            "this install is managed outside the app — update it with your system's tools"
                .to_owned(),
        );
    }
    let release = fetch_latest_release().await?;
    if release.tag != latest {
        // The release moved between the check and the click: the
        // asset names pin the checked tag, so refuse rather than
        // install a different version than the one shown.
        return Err(format!(
            "the latest release moved to {} while the update was set up — check again",
            release.tag
        ));
    }
    let Some(asset) = select_asset(&release, &target) else {
        return Err(format!(
            "the release {} carries no installable asset for this platform",
            release.tag
        ));
    };
    tracing::info!(
        "installing rediff {} from {}",
        release.tag,
        asset.download_url
    );
    let installed = install_from_asset(&target, asset, &release.tag).await?;
    tracing::info!("rediff {installed} is installed beside the running app");
    Ok(installed)
}

/// Download `asset` and land it per `target`, returning the installed
/// version. The download stages in the cache directory; the replacement
/// stages beside its target — a `.new` file renamed over the target in
/// one step — so the swap is atomic on one filesystem and the running
/// app is never left without an executable.
async fn install_from_asset(
    target: &InstallTarget,
    asset: &Asset,
    version: &str,
) -> Result<String, String> {
    let scratch = download_scratch_path()?;
    download_to(&asset.download_url, &scratch).await?;
    let result = match target {
        InstallTarget::AppImage(appimage) => replace_appimage(appimage, &scratch),
        InstallTarget::Binary(exe) => replace_binary_from_tarball(exe, &scratch),
        InstallTarget::Bundle(bundle) => replace_bundle(bundle, &scratch),
        InstallTarget::Exe(exe) => replace_exe_from_zip(exe, &scratch),
        // Filtered by the caller: a managed target never installs.
        InstallTarget::Managed => {
            return Err(
                "this install is managed outside the app — update it with your system's tools"
                    .to_owned(),
            );
        }
    };
    let _ = fs::remove_file(&scratch);
    result?;
    Ok(version.to_owned())
}

/// The scratch file the download lands in, under the cache directory.
fn download_scratch_path() -> Result<PathBuf, String> {
    crate::recent::store_dir()
        .map(|dir| dir.join("update-download"))
        .ok_or_else(|| "the platform offers no cache directory for the download".to_owned())
}

/// Fetch `url` into `dest`, replacing whatever stands there. Release
/// assets are at most a hundred megabytes — the same ceiling the LSP
/// auto-download rides under — and the containers decode from the file
/// anyway.
async fn download_to(url: &str, dest: &Path) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("rediff-desktop/", env!("CARGO_PKG_VERSION")))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|err| format!("cannot build the download client: {err}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| format!("cannot reach the release asset: {err}"))?
        .error_for_status()
        .map_err(|err| format!("the release asset answer failed: {err}"))?;
    let bytes = response
        .bytes()
        .await
        .map_err(|err| format!("the release asset could not be read: {err}"))?;
    fs::write(dest, &bytes).map_err(|err| format!("the download could not be written: {err}"))
}

/// The staged path beside `target`: the target's own spelling with
/// `.new` appended — same directory, so the rename over the target is
/// atomic and never crosses a filesystem.
fn staged_path(target: &Path) -> PathBuf {
    let mut staged = target.as_os_str().to_os_string();
    staged.push(".new");
    PathBuf::from(staged)
}

/// Replace the `AppImage` file: the download *is* the `AppImage` —
/// copied beside it (the cache directory may sit on another
/// filesystem, so the staging copy is a copy, never a rename), made
/// executable, and renamed over in one step.
fn replace_appimage(appimage: &Path, download: &Path) -> Result<(), String> {
    let staged = staged_path(appimage);
    fs::copy(download, &staged)
        .map_err(|err| format!("the download could not be staged beside the AppImage: {err}"))?;
    set_executable(&staged)?;
    fs::rename(&staged, appimage)
        .map_err(|err| format!("the AppImage could not be replaced: {err}"))
}

/// Replace a bare binary from the tarball: the `usr/bin/rediff-desktop`
/// member out of it, staged beside the running binary, made executable,
/// and renamed over in one step.
fn replace_binary_from_tarball(exe: &Path, download: &Path) -> Result<(), String> {
    let file = fs::File::open(download)
        .map_err(|err| format!("the downloaded tarball cannot be read: {err}"))?;
    let decoder = flate2::read::GzDecoder::new(io::BufReader::new(file));
    let mut archive = tar::Archive::new(decoder);
    let mut binary = None;
    for item in archive
        .entries()
        .map_err(|err| format!("the tarball cannot be read: {err}"))?
    {
        let mut item = item.map_err(|err| format!("the tarball's entry cannot be read: {err}"))?;
        let path = item
            .path()
            .map_err(|err| format!("the tarball carries a member with no name: {err}"))?;
        if path.as_ref() != Path::new("usr/bin/rediff-desktop") {
            continue;
        }
        let mut bytes = Vec::new();
        item.read_to_end(&mut bytes)
            .map_err(|err| format!("the tarball's binary could not be read: {err}"))?;
        binary = Some(bytes);
        break;
    }
    let Some(bytes) = binary else {
        return Err("the tarball carries no usr/bin/rediff-desktop".to_owned());
    };
    let staged = staged_path(exe);
    fs::write(&staged, &bytes)
        .map_err(|err| format!("the binary could not be staged beside the app: {err}"))?;
    set_executable(&staged)?;
    fs::rename(&staged, exe).map_err(|err| format!("the binary could not be replaced: {err}"))
}

/// Replace the macOS bundle: the zip unpacks into a staging directory
/// beside the running bundle — same filesystem, so the swaps below are
/// renames — the old bundle moves aside as `.old`, the new one takes
/// its place. The `.old` sibling is removed at the next start.
fn replace_bundle(bundle: &Path, download: &Path) -> Result<(), String> {
    let staging = staging_dir(bundle);
    fs::create_dir_all(&staging)
        .map_err(|err| format!("the bundle's staging directory could not be created: {err}"))?;
    let result = unpack_bundle_zip(download, &staging).and_then(|new_bundle| {
        let aside = aside_path(bundle);
        fs::rename(bundle, &aside)
            .map_err(|err| format!("the running bundle could not be moved aside: {err}"))?;
        match fs::rename(&new_bundle, bundle) {
            Ok(()) => Ok(()),
            Err(err) => {
                // Put the old bundle back before reporting: the app's
                // own install site must not end up empty.
                let _ = fs::rename(&aside, bundle);
                Err(format!(
                    "the new bundle could not be moved into place: {err}"
                ))
            }
        }
    });
    let _ = fs::remove_dir_all(&staging);
    result
}

/// The zip's bundle out of it, unpacked into `staging`, returned as
/// the path the swap moves into place. Members that do not normalize
/// inside the staging directory — absolute paths, `..` segments — are
/// skipped: the archive comes off a network. The bundle is the
/// staging directory's single root entry once the unpack ends: the
/// release zip carries exactly one `.app` directory at its root.
fn unpack_bundle_zip(download: &Path, staging: &Path) -> Result<PathBuf, String> {
    let file = fs::File::open(download)
        .map_err(|err| format!("the downloaded zip cannot be read: {err}"))?;
    let mut archive = zip::ZipArchive::new(io::BufReader::new(file))
        .map_err(|err| format!("the zip cannot be read: {err}"))?;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|err| format!("the zip's entry could not be read: {err}"))?;
        if !file.is_file() {
            continue;
        }
        let member = Path::new(file.name()).to_path_buf();
        let Some(target) = sanitize_member(staging, &member) else {
            tracing::warn!("skipping unsafe archive member `{}`", member.display());
            continue;
        };
        let mode = file.unix_mode();
        write_member(&mut file, &target, mode)?;
    }
    let mut entries = fs::read_dir(staging)
        .map_err(|err| format!("the unpacked staging directory cannot be read: {err}"))?;
    let mut bundle = None;
    for entry in entries.by_ref() {
        let entry =
            entry.map_err(|err| format!("the unpacked staging directory cannot be read: {err}"))?;
        if bundle.is_some() {
            return Err("the zip carries more than one root entry — not a bundle".to_owned());
        }
        if entry
            .file_type()
            .map_err(|err| format!("the unpacked entry's type cannot be read: {err}"))?
            .is_dir()
        {
            bundle = Some(entry.path());
        }
    }
    bundle.ok_or_else(|| "the zip carries no bundle directory".to_owned())
}

/// Write one archive member under its sanitized target, creating the
/// parent directories and applying the permission bits the member
/// declares — only the permission bits: an archive off a network must
/// not be able to hand the app setuid or sticky bits.
fn write_member<R: Read>(mut reader: R, target: &Path, mode: Option<u32>) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("a directory could not be created: {err}"))?;
    }
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|err| format!("an archive member could not be read: {err}"))?;
    fs::write(target, &bytes)
        .map_err(|err| format!("an archive member could not be written: {err}"))?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(target, fs::Permissions::from_mode(mode & 0o777))
            .map_err(|err| format!("an archive member's permissions could not be set: {err}"))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

/// `member` resolved inside `dest`, or `None` when it does not
/// normalize under `dest` (absolute, empty, or carrying a `..`).
fn sanitize_member(dest: &Path, member: &Path) -> Option<PathBuf> {
    let mut out = dest.to_path_buf();
    let mut pushed = false;
    for component in member.components() {
        match component {
            Component::Normal(part) => {
                out.push(part);
                pushed = true;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    pushed.then_some(out)
}

/// Replace a Windows exe from the zip: the `rediff-desktop.exe` member
/// staged beside the running exe, the running one moved aside as
/// `.old` — Windows allows renaming a running executable — and the
/// staged one renamed into place. The `.old` file is removed at the
/// next start.
fn replace_exe_from_zip(exe: &Path, download: &Path) -> Result<(), String> {
    let file = fs::File::open(download)
        .map_err(|err| format!("the downloaded zip cannot be read: {err}"))?;
    let mut archive = zip::ZipArchive::new(io::BufReader::new(file))
        .map_err(|err| format!("the zip cannot be read: {err}"))?;
    let mut bytes: Vec<u8> = Vec::new();
    let mut found = false;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|err| format!("the zip's entry could not be read: {err}"))?;
        let member_name = Path::new(file.name())
            .file_name()
            .and_then(|name| name.to_str());
        if !file.is_file() || member_name != Some("rediff-desktop.exe") {
            continue;
        }
        file.read_to_end(&mut bytes)
            .map_err(|err| format!("the zip's exe could not be read: {err}"))?;
        found = true;
        break;
    }
    if !found {
        return Err("the zip carries no rediff-desktop.exe".to_owned());
    }
    let staged = staged_path(exe);
    fs::write(&staged, &bytes)
        .map_err(|err| format!("the exe could not be staged beside the app: {err}"))?;
    let aside = aside_path(exe);
    fs::rename(exe, &aside)
        .map_err(|err| format!("the running exe could not be moved aside: {err}"))?;
    if let Err(err) = fs::rename(&staged, exe) {
        // Put the old exe back before reporting: the install site must
        // not end up empty.
        let _ = fs::rename(&aside, exe);
        return Err(format!("the new exe could not be moved into place: {err}"));
    }
    Ok(())
}

/// The `.old` path beside `target` — the running app's predecessor,
/// parked until the next start removes it.
fn aside_path(target: &Path) -> PathBuf {
    let mut aside = target.as_os_str().to_os_string();
    aside.push(".old");
    PathBuf::from(aside)
}

/// The staging directory a bundle unpacks into, beside the bundle
/// itself — same filesystem, so the swap stays a rename.
fn staging_dir(bundle: &Path) -> PathBuf {
    let mut staged = parent_of(bundle).to_path_buf();
    staged.push(format!(".rediff-staging-{}", std::process::id()));
    staged
}

/// Make `path` executable — unix only; windows executables carry no
/// permission bits to set.
fn set_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("the staged file could not be made executable: {err}"))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Start an install of the update tagged `latest` on a thread of its
/// own — the download and the file swap stay off the UI thread — and
/// hand the answer back over the receiver. A dropped receiver ends the
/// attempt with it.
pub fn start_install(latest: String) -> oneshot::Receiver<Result<String, String>> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("rediff-update-install".to_owned())
        .spawn(move || {
            let outcome = check_runtime().map_or_else(
                || Err("the update install cannot start its runtime".to_owned()),
                |runtime| runtime.block_on(install(&latest)),
            );
            let _ = tx.send(outcome);
        })
        .expect("the update-install thread spawns");
    rx
}

// ----------------------------------------------------------------------
// The leftovers a replacement leaves behind
// ----------------------------------------------------------------------

/// Remove what a previous in-place update left beside the running app:
/// the Windows exe's `.old` and the macOS bundle's `.old` sibling.
/// Called at startup, when nothing holds them any more. Best effort by
/// contract — a leftover is clutter, never a failure.
// The body does file work on macOS and Windows; only the Linux
// expansion — where both cfg blocks compile out — is const-shaped, and
// the lint's Linux-only view cannot see the difference.
#[allow(clippy::missing_const_for_fn)]
pub fn cleanup_stale_replacements() {
    #[cfg(windows)]
    {
        if let Ok(exe) = std::env::current_exe() {
            let aside = aside_path(&exe);
            match fs::remove_file(&aside) {
                Ok(()) => tracing::info!("the previous exe's leftover was removed"),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => tracing::warn!("the exe's leftover could not be removed: {err}"),
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Some(bundle) = enclosing_bundle(&exe) else {
            return;
        };
        let aside = aside_path(&bundle);
        match fs::remove_dir_all(&aside) {
            Ok(()) => tracing::info!("the previous bundle's leftover was removed"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!("the bundle's leftover could not be removed: {err}"),
        }
    }
    // Linux replaces in place — the `.new` file renamed over the
    // target leaves nothing behind — so unix-less-of-macOS needs no
    // cleanup here.
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------------
    // Versions
    // ------------------------------------------------------------------

    #[test]
    fn a_plain_version_parses_its_components() {
        let version = Version::parse("0.2.0");
        assert_eq!(version.core, vec![0, 2, 0]);
        assert_eq!(version.pre, None);
        // The tag's leading `v` is not the version's.
        assert_eq!(Version::parse("v0.2.0"), version);
        assert_eq!(Version::parse("V0.2.0"), version);
    }

    #[test]
    fn a_prerelease_parses_apart_from_its_core() {
        let version = Version::parse("0.2.0-rc1");
        assert_eq!(version.core, vec![0, 2, 0]);
        assert_eq!(version.pre.as_deref(), Some("rc1"));
    }

    #[test]
    fn a_newer_core_outranks_an_older_one() {
        assert!(Version::parse("0.2.0").is_newer_than(&Version::parse("0.1.9")));
        assert!(Version::parse("1.0.0").is_newer_than(&Version::parse("0.99.99")));
        assert!(Version::parse("0.10.0").is_newer_than(&Version::parse("0.9.0")));
        // The other direction never is.
        assert!(!Version::parse("0.1.9").is_newer_than(&Version::parse("0.2.0")));
    }

    #[test]
    fn trailing_zeros_carry_no_weight() {
        // Semver's own rule: 0.2 and 0.2.0 are the same version.
        assert!(!Version::parse("0.2").is_newer_than(&Version::parse("0.2.0")));
        assert!(!Version::parse("0.2.0").is_newer_than(&Version::parse("0.2")));
        assert!(!Version::parse("1.0.0").is_newer_than(&Version::parse("1")));
    }

    #[test]
    fn an_equal_version_is_never_newer() {
        assert!(!Version::parse("0.1.0").is_newer_than(&Version::parse("0.1.0")));
        // An older tag is no news either.
        assert!(!Version::parse("0.0.9").is_newer_than(&Version::parse("0.1.0")));
    }

    #[test]
    fn a_plain_release_beats_the_prerelease_it_follows() {
        assert!(Version::parse("0.2.0").is_newer_than(&Version::parse("0.2.0-rc1")));
        assert!(!Version::parse("0.2.0-rc1").is_newer_than(&Version::parse("0.2.0")));
        // Two pre-releases compare equal — the ordering is undefined
        // by design, and rediff ships none.
        assert!(!Version::parse("0.2.0-rc1").is_newer_than(&Version::parse("0.2.0-rc2")));
    }

    #[test]
    fn a_malformed_component_counts_as_zero() {
        // A tag the parse cannot read must not crash the check: it
        // stands at its numeric prefix, which is never newer than the
        // app's own well-formed version.
        assert!(!Version::parse("release-day").is_newer_than(&Version::parse("0.1.0")));
        assert_eq!(Version::parse("0.x.1").core, vec![0, 0, 1]);
    }

    // ------------------------------------------------------------------
    // The check's verdict
    // ------------------------------------------------------------------

    #[test]
    fn a_newer_tag_classifies_as_available() {
        match classify(
            "0.1.0",
            "0.2.0",
            "https://github.com/s3rius/rediff/releases/tag/0.2.0",
        ) {
            CheckOutcome::Available {
                latest,
                release_url,
            } => {
                assert_eq!(latest, "0.2.0");
                assert!(release_url.starts_with("https://"));
            }
            CheckOutcome::UpToDate => panic!("the newer tag is an update"),
        }
    }

    #[test]
    fn an_older_or_equal_tag_classifies_as_up_to_date() {
        for tag in ["0.1.0", "0.0.9", "v0.1.0"] {
            assert!(
                matches!(
                    classify("0.1.0", tag, "https://example.com"),
                    CheckOutcome::UpToDate
                ),
                "{tag}"
            );
        }
    }

    // ------------------------------------------------------------------
    // The cache
    // ------------------------------------------------------------------

    #[test]
    fn a_stored_check_reads_back_within_its_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("update-check.json");
        let outcome = CheckOutcome::Available {
            latest: "0.2.0".to_owned(),
            release_url: "https://example.com/release".to_owned(),
        };
        store_check_at(&path, &outcome);
        assert_eq!(load_cached_check_at(&path), Some(outcome));
    }

    #[test]
    fn a_check_older_than_its_day_is_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("update-check.json");
        // A moment a day plus an hour back: past the TTL.
        let ttl = i64::try_from(CACHE_TTL.as_secs()).expect("the TTL fits an i64");
        let stale = CachedCheck {
            checked_at_unix: crate::github_auth::unix_now() - ttl - 3600,
            outcome: CheckOutcome::UpToDate,
        };
        fs::write(&path, serde_json::to_string(&stale).expect("serializes")).expect("writes");
        assert_eq!(load_cached_check_at(&path), None);
    }

    #[test]
    fn a_future_moment_reads_as_stale_not_fresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("update-check.json");
        // The clock ran backwards past the stored moment: stale, never
        // forever fresh.
        let future = CachedCheck {
            checked_at_unix: crate::github_auth::unix_now() + 3600,
            outcome: CheckOutcome::UpToDate,
        };
        fs::write(&path, serde_json::to_string(&future).expect("serializes")).expect("writes");
        assert_eq!(load_cached_check_at(&path), None);
    }

    #[test]
    fn a_missing_or_corrupt_cache_reads_as_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("update-check.json");
        assert_eq!(load_cached_check_at(&path), None);
        fs::write(&path, "not json at all").expect("writes");
        assert_eq!(load_cached_check_at(&path), None);
    }

    // ------------------------------------------------------------------
    // The install target's rules
    // ------------------------------------------------------------------

    #[test]
    fn the_asset_suffix_follows_the_target_and_the_arch() {
        let appimage = InstallTarget::AppImage(PathBuf::from("/home/u/rediff.AppImage"));
        let binary = InstallTarget::Binary(PathBuf::from("/home/u/.local/bin/rediff-desktop"));
        let bundle = InstallTarget::Bundle(PathBuf::from("/Applications/rediff-desktop.app"));
        let exe = InstallTarget::Exe(PathBuf::from("C:/rediff/rediff-desktop.exe"));
        assert_eq!(asset_suffix(&appimage, "x86_64"), Some("-x86_64.AppImage"));
        assert_eq!(asset_suffix(&binary, "x86_64"), Some("-x86_64.tar.gz"));
        assert_eq!(asset_suffix(&bundle, "aarch64"), Some("-apple-darwin.zip"));
        assert_eq!(asset_suffix(&exe, "x86_64"), Some("-windows.zip"));
        // The linux releases are x86_64-only.
        assert_eq!(asset_suffix(&appimage, "aarch64"), None);
        assert_eq!(asset_suffix(&binary, "aarch64"), None);
        // A managed target installs nothing.
        assert_eq!(asset_suffix(&InstallTarget::Managed, "x86_64"), None);
    }

    fn release_with(assets: &[&str]) -> Release {
        Release {
            tag: "0.2.0".to_owned(),
            url: "https://example.com/release".to_owned(),
            assets: assets
                .iter()
                .map(|name| Asset {
                    name: (*name).to_owned(),
                    download_url: format!("https://example.com/download/{name}"),
                })
                .collect(),
        }
    }

    #[test]
    fn the_picker_finds_the_platform_asset_by_its_exact_name() {
        let release = release_with(&[
            "rediff-desktop-0.2.0-x86_64.AppImage",
            "rediff-desktop-0.2.0-x86_64.tar.gz",
            "rediff-desktop-0.2.0-aarch64-apple-darwin.zip",
            "rediff-desktop-0.2.0-x86_64-windows.zip",
        ]);
        let appimage = InstallTarget::AppImage(PathBuf::from("/home/u/rediff.AppImage"));
        let asset = select_asset(&release, &appimage).expect("the AppImage asset");
        assert_eq!(asset.name, "rediff-desktop-0.2.0-x86_64.AppImage");
        let bundle = InstallTarget::Bundle(PathBuf::from("/Applications/rediff-desktop.app"));
        let asset = select_asset(&release, &bundle).expect("the darwin zip");
        assert!(asset.name.ends_with("-apple-darwin.zip"));
    }

    #[test]
    fn the_picker_falls_back_to_the_suffix_when_the_tag_spelling_differs() {
        // The release's tag carries a spelling the asset name does not
        // pin — the suffix alone still finds it.
        let release = Release {
            tag: "0.2.0".to_owned(),
            url: String::new(),
            assets: vec![Asset {
                name: "rediff-desktop-nightly-x86_64.AppImage".to_owned(),
                download_url: "https://example.com/download".to_owned(),
            }],
        };
        let appimage = InstallTarget::AppImage(PathBuf::from("/home/u/rediff.AppImage"));
        assert!(select_asset(&release, &appimage).is_some());
    }

    #[test]
    fn a_release_without_a_platform_asset_picks_nothing() {
        let release = release_with(&["rediff-desktop-0.2.0-x86_64.AppImage"]);
        let exe = InstallTarget::Exe(PathBuf::from("C:/rediff/rediff-desktop.exe"));
        assert!(select_asset(&release, &exe).is_none());
        assert!(select_asset(&release, &InstallTarget::Managed).is_none());
    }

    // ------------------------------------------------------------------
    // The staging paths
    // ------------------------------------------------------------------

    #[test]
    fn the_staged_and_aside_paths_sit_beside_their_target() {
        let target = Path::new("/home/u/rediff-desktop");
        assert_eq!(
            staged_path(target),
            PathBuf::from("/home/u/rediff-desktop.new")
        );
        assert_eq!(
            aside_path(target),
            PathBuf::from("/home/u/rediff-desktop.old")
        );
    }

    #[test]
    fn the_parent_of_a_path_is_its_directory() {
        assert_eq!(parent_of(Path::new("/home/u/app")), Path::new("/home/u"));
        // A path with no parent stands for its own directory.
        assert_eq!(parent_of(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn a_writable_directory_accepts_the_probe() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(dir_writable(dir.path()));
        // The probe leaves nothing behind.
        assert_eq!(
            fs::read_dir(dir.path()).expect("readable").count(),
            0,
            "the probe was removed"
        );
    }

    #[test]
    fn a_missing_directory_is_not_writable() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!dir_writable(&dir.path().join("nowhere")));
    }

    // ------------------------------------------------------------------
    // The member sanitizer
    // ------------------------------------------------------------------

    #[test]
    fn unsafe_member_paths_are_refused() {
        let dest = Path::new("/staging");
        assert_eq!(
            sanitize_member(
                dest,
                Path::new("rediff-desktop.app/Contents/MacOS/rediff-desktop")
            ),
            Some(PathBuf::from(
                "/staging/rediff-desktop.app/Contents/MacOS/rediff-desktop"
            ))
        );
        // Absolute paths and parent segments escape the staging root.
        assert_eq!(sanitize_member(dest, Path::new("/etc/passwd")), None);
        assert_eq!(sanitize_member(dest, Path::new("../escape")), None);
        assert_eq!(sanitize_member(dest, Path::new("a/../../escape")), None);
    }

    // ------------------------------------------------------------------
    // The replacement mechanics
    // ------------------------------------------------------------------

    /// A tarball carrying one member at `member` with the bytes and
    /// the mode the test hands it — the release layout's shape.
    fn make_tarball(member: &str, bytes: &[u8], mode: u32) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            let mut header = tar::Header::new_gnu();
            header.set_mode(mode);
            header.set_size(u64::try_from(bytes.len()).expect("the length fits"));
            header.set_entry_type(tar::EntryType::Regular);
            builder
                .append_data(&mut header, member, bytes)
                .expect("the member appends");
            builder.finish().expect("the tarball finishes");
        }
        gz.finish().expect("the gzip finishes")
    }

    /// A zip carrying the given members with their bytes.
    fn make_zip(members: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::{Cursor, Write as _};
        // The writer seeks over its output to rewrite the local
        // headers: a cursor over the bytes stands in for a file.
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in members {
            writer
                .start_file(
                    *name,
                    zip::write::SimpleFileOptions::default().unix_permissions(0o644),
                )
                .expect("the member starts");
            writer.write_all(bytes).expect("the member writes");
        }
        writer.finish().expect("the zip finishes").into_inner()
    }

    #[test]
    fn a_tarball_replaces_the_binary_and_makes_it_executable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rediff-desktop");
        fs::write(&exe, b"old").expect("the old binary stands");
        let download = dir.path().join("download.tar.gz");
        fs::write(
            &download,
            make_tarball("usr/bin/rediff-desktop", b"new binary", 0o755),
        )
        .expect("the download writes");

        replace_binary_from_tarball(&exe, &download).expect("the replace");

        assert_eq!(fs::read(&exe).expect("the exe"), b"new binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&exe).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "the binary is executable");
        }
        // The staged `.new` file is gone — renamed over the target.
        assert!(!dir.path().join("rediff-desktop.new").exists());
    }

    #[test]
    fn a_tarball_without_the_binary_fails_and_leaves_the_app_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rediff-desktop");
        fs::write(&exe, b"old").expect("the old binary stands");
        let download = dir.path().join("download.tar.gz");
        fs::write(
            &download,
            make_tarball("usr/share/doc/readme", b"docs", 0o644),
        )
        .expect("the download writes");

        assert!(replace_binary_from_tarball(&exe, &download).is_err());
        // The running binary stands untouched: a failed replace never
        // reaches the target.
        assert_eq!(fs::read(&exe).expect("the exe"), b"old");
    }

    #[test]
    fn a_bundle_swap_moves_the_old_aside_and_lands_the_new() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("rediff-desktop.app");
        // The old bundle: a marker file the swap must move aside whole.
        fs::create_dir_all(bundle.join("Contents/MacOS")).expect("the dirs");
        fs::write(bundle.join("marker"), b"old").expect("the marker");

        let download = dir.path().join("download.zip");
        fs::write(
            &download,
            make_zip(&[
                ("rediff-desktop.app/marker", b"new"),
                ("rediff-desktop.app/Contents/MacOS/rediff-desktop", b"bin"),
            ]),
        )
        .expect("the download writes");

        replace_bundle(&bundle, &download).expect("the swap");

        // The new bundle stands in its place…
        assert_eq!(fs::read(bundle.join("marker")).expect("the marker"), b"new");
        // …the old one parked as `.old` for the next start to remove…
        let aside = dir.path().join("rediff-desktop.app.old");
        assert_eq!(
            fs::read(aside.join("marker")).expect("the aside marker"),
            b"old"
        );
        // …and the staging directory gone.
        assert!(
            !fs::read_dir(dir.path())
                .expect("readable")
                .any(|entry| entry
                    .expect("the entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rediff-staging")),
            "the staging directory was removed"
        );
    }

    #[test]
    fn a_bundle_zip_without_a_root_directory_fails_and_leaves_the_app_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("rediff-desktop.app");
        fs::create_dir_all(&bundle).expect("the dirs");
        fs::write(bundle.join("marker"), b"old").expect("the marker");

        let download = dir.path().join("download.zip");
        fs::write(&download, make_zip(&[("loose", b"x")])).expect("the download writes");

        assert!(replace_bundle(&bundle, &download).is_err());
        assert_eq!(fs::read(bundle.join("marker")).expect("the marker"), b"old");
    }

    #[test]
    fn an_exe_swap_parks_the_running_one_aside() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rediff-desktop.exe");
        fs::write(&exe, b"old exe").expect("the old exe stands");
        let download = dir.path().join("download.zip");
        fs::write(&download, make_zip(&[("rediff-desktop.exe", b"new exe")]))
            .expect("the download writes");

        replace_exe_from_zip(&exe, &download).expect("the swap");

        assert_eq!(fs::read(&exe).expect("the exe"), b"new exe");
        assert_eq!(
            fs::read(dir.path().join("rediff-desktop.exe.old")).expect("the aside"),
            b"old exe"
        );
    }

    #[test]
    fn a_zip_without_the_exe_fails_and_leaves_the_app_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rediff-desktop.exe");
        fs::write(&exe, b"old exe").expect("the old exe stands");
        let download = dir.path().join("download.zip");
        fs::write(&download, make_zip(&[("other.txt", b"x")])).expect("the download writes");

        assert!(replace_exe_from_zip(&exe, &download).is_err());
        assert_eq!(fs::read(&exe).expect("the exe"), b"old exe");
    }

    /// The live check: the real GitHub, the real latest release. Run it
    /// by hand — `cargo nextest run --run-ignored only
    /// the_live_check` — ; it stays out of every ordinary suite run.
    #[test]
    #[ignore = "needs network"]
    fn the_live_check_reads_the_latest_release() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let release = runtime
            .block_on(fetch_latest_release())
            .expect("the release");
        assert!(
            release.tag.starts_with(|c: char| c.is_ascii_digit()),
            "{}",
            release.tag
        );
        assert!(!release.assets.is_empty(), "the release carries assets");
        println!("latest: {} — {} assets", release.tag, release.assets.len());
    }
}
