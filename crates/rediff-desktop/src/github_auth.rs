//! The GitHub sign-in: the OAuth device flow's driver and the token
//! store. The config file holds no credential — what the flow issues
//! stands in its own file under the config directory, read back at
//! every pull-request fetch.
//!
//! The flow itself lives in [`rediff_core::github`]; this module owns
//! the shape around it: the thread the poll runs on (the UI thread
//! never blocks on it, and the review worker's queue stays free), the
//! events the Settings page drains off the channel, and the on-disk
//! store — access token, the refresh companion, the expiry, and the
//! login the page greets by.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use rediff_core::{
    RediffResult,
    github::{self, DeviceToken, GithubUser},
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize as _;

/// The store file's name under the config directory — beside the
/// config file itself, which it deliberately does not touch.
const TOKEN_FILE: &str = "github_token.json";

/// How far ahead of the expiry a stale token refreshes: a fetch that
/// lands mid-expiry would fail where a moment's patience would have
/// saved it.
pub const REFRESH_MARGIN_SECS: i64 = 60;

/// One sign-in attempt's answers to the Settings page, riding the
/// channel the page drains.
#[derive(Debug)]
pub enum SignInEvent {
    /// GitHub issued the codes: the page shows the user code at the
    /// verification URI while the poll runs.
    Prompt {
        user_code: String,
        verification_uri: String,
    },
    /// The attempt ended — the stored sign-in, or the reason there is
    /// none.
    Finished(Result<GithubAuth, String>),
}

/// The stored GitHub sign-in: what the device flow issued, as the
/// store file carries it. The secrets' serialization is explicit —
/// secrecy blocks the derive on purpose, and this store is the one
/// place the credential leaves memory by design (locked to the owner
/// on unix).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GithubAuth {
    /// The API credential the pull-request list rides.
    #[serde(serialize_with = "serialize_secret")]
    pub access_token: SecretString,
    /// The companion the device flow rotates — `None` for a
    /// non-expiring token, which never carries one.
    #[serde(serialize_with = "serialize_optional_secret")]
    pub refresh_token: Option<SecretString>,
    /// When the access token expires, in Unix seconds — `None` for a
    /// non-expiring token.
    pub expires_at: Option<i64>,
    /// The signed-in account's login, as the API reported it at
    /// sign-in — the Settings page greets by it.
    pub login: Option<String>,
    /// The signed-in account's avatar URL, as the API reported it at
    /// sign-in — the reviewer's avatar on every comment. `None` for a
    /// sign-in stored before the field existed, or an account without
    /// an avatar.
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// One secret as its plaintext — the store file's shape; secrecy's
/// own derive guard is lifted here by design.
fn serialize_secret<S: serde::Serializer>(
    secret: &SecretString,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    secret.expose_secret().serialize(serializer)
}

/// [`serialize_secret`] over the optional companion — `null` when no
/// companion stands. The `&Option` is serde's own contract: the
/// `serialize_with` attribute hands the field's reference over as it
/// stands.
#[allow(clippy::ref_option)]
fn serialize_optional_secret<S: serde::Serializer>(
    secret: &Option<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match secret {
        Some(secret) => Some(secret.expose_secret()).serialize(serializer),
        None => None::<String>.serialize(serializer),
    }
}

impl GithubAuth {
    /// Whether the access token has expired — or will within the
    /// refresh margin — at `now_unix`: the fetch refreshes ahead of
    /// the expiry rather than dying on it.
    #[must_use]
    pub fn needs_refresh(&self, now_unix: i64) -> bool {
        self.expires_at
            .is_some_and(|expires_at| now_unix + REFRESH_MARGIN_SECS >= expires_at)
    }

    /// The pair as the device flow issued it, the expiry computed from
    /// its lifetime and the account's face attached.
    fn from_token(token: DeviceToken, user: Option<GithubUser>) -> Self {
        let now_unix = unix_now();
        Self {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            expires_at: token
                .expires_in
                .map(|secs| now_unix + i64::try_from(secs).unwrap_or(i64::MAX)),
            login: user
                .as_ref()
                .map(|user| user.login.trim().to_owned())
                .filter(|login| !login.is_empty()),
            avatar_url: user.and_then(|user| user.avatar_url),
        }
    }
}

/// The current Unix time in seconds — the store's expiry clock.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(i64::MIN, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

// ----------------------------------------------------------------------
// The store
// ----------------------------------------------------------------------

/// The store file: `github_token.json` under the config directory —
/// `None` where the platform offers no config directory.
///
/// The test build stands no store: the machine's own sign-in is never
/// read, written, or cleared from a test. Every GitHub job fails at the
/// auth read — before any network — so no test spends the developer's
/// rate limits, whatever stands in the real config directory.
#[must_use]
#[cfg(not(test))]
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("rediff").join(TOKEN_FILE))
}

/// The test build's stand-in: no store stands, so no sign-in is ever
/// read — the note on the real path carries the why.
#[must_use]
#[cfg(test)]
pub const fn default_path() -> Option<PathBuf> {
    None
}

/// The stored sign-in, `None` when the file is missing, unreadable, or
/// does not parse — a corrupt store is a missing one: the user signs
/// in again.
#[must_use]
pub fn load() -> Option<GithubAuth> {
    load_at(default_path().as_deref())
}

/// [`load`] at `path` — `None` when no path stands (the platform has
/// no config directory) or the file holds nothing readable.
#[must_use]
pub fn load_at(path: Option<&Path>) -> Option<GithubAuth> {
    let raw = fs::read_to_string(path?).ok()?;
    serde_json::from_str::<GithubAuth>(&raw).ok()
}

/// Store `auth`, replacing whatever stood. Best effort by contract: a
/// failure is logged, never raised — the sign-in stands in memory
/// either way.
pub fn store(auth: &GithubAuth) {
    store_at(default_path().as_deref(), auth);
}

/// [`store`] at `path`: the directory is created, the write atomic (a
/// temp file renamed over the target — an interrupted write never
/// leaves a truncated credential behind), and on unix the file locked
/// to its owner alone. A missing path (no config directory) keeps
/// nothing.
pub fn store_at(path: Option<&Path>, auth: &GithubAuth) {
    let Some(path) = path else {
        return;
    };
    let Some(dir) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        tracing::warn!("the GitHub token path has no parent directory");
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the GitHub token directory could not be created: {err}",);
        return;
    }
    let raw = match serde_json::to_string_pretty(auth) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the GitHub sign-in could not be serialized: {err}");
            return;
        }
    };
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the GitHub token temp file could not be created in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the GitHub token temp file could not be written: {err}");
        return;
    }
    #[cfg(unix)]
    lock_to_owner(tmp.path());
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("the GitHub token file could not be replaced: {err}");
    }
}

/// Lock the file to its owner alone — unix only; elsewhere the store
/// rides the directory's own permissions.
#[cfg(unix)]
fn lock_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        tracing::warn!("the GitHub token file's permissions could not be set: {err}",);
    }
}

/// Forget the stored sign-in: the file goes. Best effort — a failure
/// is logged, never raised.
pub fn clear() {
    clear_at(default_path().as_deref());
}

/// [`clear`] at `path` — a missing file is already gone, and a missing
/// path keeps nothing.
pub fn clear_at(path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    match fs::remove_file(path) {
        Ok(()) => tracing::info!("the GitHub sign-in is forgotten"),
        // A missing file is the common case: nothing ever stood.
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!("the GitHub token file could not be removed: {err}");
        }
    }
}

// ----------------------------------------------------------------------
// The sign-in driver
// ----------------------------------------------------------------------

/// Start a sign-in attempt: the device flow runs on its own thread —
/// the poll can run for the codes' whole lifetime (GitHub's default:
/// fifteen minutes) and neither the UI thread nor the review worker
/// ever blocks on it — and its answers ride the returned channel out
/// to the page that started it. The channel ends when the attempt
/// does; a dropped receiver ends the thread with it.
#[must_use]
pub fn start_sign_in() -> UnboundedReceiver<SignInEvent> {
    let (tx, rx) = mpsc::unbounded();
    std::thread::Builder::new()
        .name("rediff-github-signin".to_owned())
        .spawn(move || run_sign_in(&tx))
        .expect("the GitHub sign-in thread spawns");
    rx
}

/// The sign-in thread: run the flow on a small runtime of its own —
/// the poll sleeps between its asks — and hand the answer out. The
/// store stands before the page hears: a fetch that lands right after
/// the sign-in reads the new token.
fn run_sign_in(tx: &UnboundedSender<SignInEvent>) {
    let Some(runtime) = sign_in_runtime() else {
        let _ = tx.unbounded_send(SignInEvent::Finished(Err(
            "the GitHub sign-in cannot start its runtime".to_owned(),
        )));
        return;
    };
    let event = match runtime.block_on(sign_in(tx.clone())) {
        Ok(auth) => {
            store(&auth);
            SignInEvent::Finished(Ok(auth))
        }
        Err(err) => SignInEvent::Finished(Err(err.to_string())),
    };
    // A dropped receiver means the page went away mid-flight — the
    // attempt's answer has nowhere to land, and the thread is done.
    let _ = tx.unbounded_send(event);
}

/// The codes' request — the flow's first wire, and its door: with no
/// codes standing the browser never opens and the token never polls,
/// and the refusal rides the caller's `?` out as any failed flow's
/// would. The test build refuses it here: no test spends GitHub's
/// rate limits, and no test opens the developer's browser.
#[cfg(test)]
#[allow(clippy::unused_async)] // the refusal stands in for the real call's await
async fn request_codes() -> RediffResult<github::DeviceCode> {
    Err(rediff_core::RediffError::GitHub(
        "the test build refuses the GitHub sign-in — every wire stands behind the guard".to_owned(),
    ))
}

/// The real codes' request: GitHub's device endpoint, as the flow
/// asks it.
#[cfg(not(test))]
async fn request_codes() -> RediffResult<github::DeviceCode> {
    github::request_device_code(github::DEFAULT_CLIENT_ID, github::DEVICE_FLOW_SCOPE).await
}

/// The flow itself: request the codes, hand the prompt out, open the
/// browser, poll until the reviewer acts, and name the account the
/// token belongs to — best effort, a token that cannot name its
/// account is still a token.
async fn sign_in(tx: UnboundedSender<SignInEvent>) -> RediffResult<GithubAuth> {
    let code = request_codes().await?;
    // The prompt rides the channel before the browser opens: the page
    // shows the code even when the browser never lands.
    let _ = tx.unbounded_send(SignInEvent::Prompt {
        user_code: code.user_code.clone(),
        verification_uri: code.verification_uri.clone(),
    });
    open_browser(&code.verification_uri);
    let deadline = std::time::Instant::now() + code.expires_in;
    let token = github::await_device_authorization(
        github::DEFAULT_CLIENT_ID,
        &code.device_code,
        code.interval,
        deadline,
    )
    .await?;
    let user = github::fetch_user(&token.access_token)
        .await
        .ok()
        .filter(|user| !user.login.is_empty());
    Ok(GithubAuth::from_token(token, user))
}

/// A current-thread runtime with every driver for the sign-in thread —
/// the same shape the review worker builds, minus the worker's queue.
fn sign_in_runtime() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Some(runtime),
        Err(err) => {
            tracing::error!("the GitHub sign-in cannot start its runtime: {err}");
            None
        }
    }
}

/// Open `url` in the system browser — best-effort: the page already
/// shows the URI and the code, so a failed open costs the user a copy
/// and a paste, nothing more. The update toast's release-page action
/// rides it too.
pub fn open_browser(url: &str) {
    if let Err(err) = try_open_browser(url) {
        tracing::warn!("the verification page `{url}` could not be opened: {err}");
    }
}

/// The platform's opener: `open` on macOS, `xdg-open` on the rest of
/// unix, `cmd /C start` on windows.
fn try_open_browser(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(windows)]
    {
        // The empty argument is `start`'s window title.
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(login: Option<&str>) -> GithubAuth {
        GithubAuth {
            access_token: SecretString::from("gho_test"),
            refresh_token: Some(SecretString::from("ghr_test")),
            expires_at: Some(1000),
            login: login.map(str::to_owned),
            avatar_url: None,
        }
    }

    #[test]
    fn a_stored_sign_in_comes_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TOKEN_FILE);
        assert!(
            load_at(Some(path.as_path())).is_none(),
            "nothing stands yet"
        );

        store_at(Some(path.as_path()), &auth(Some("octocat")));

        let loaded = load_at(Some(path.as_path())).expect("the sign-in loads");
        assert_eq!(loaded.access_token.expose_secret(), "gho_test");
        assert_eq!(
            loaded
                .refresh_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("ghr_test")
        );
        assert_eq!(loaded.expires_at, Some(1000));
        assert_eq!(loaded.login.as_deref(), Some("octocat"));
        // One file per store: the token stands under its own name.
        assert!(path.exists());
    }

    #[test]
    fn a_corrupt_store_is_a_missing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TOKEN_FILE);
        fs::write(&path, "not json at all").expect("writes");
        assert!(load_at(Some(path.as_path())).is_none());
        // A store over the corrupt file stands again.
        store_at(Some(path.as_path()), &auth(None));
        assert!(load_at(Some(path.as_path())).is_some());
    }

    #[test]
    fn clearing_removes_the_file_and_tolerates_its_absence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TOKEN_FILE);
        store_at(Some(path.as_path()), &auth(None));
        clear_at(Some(path.as_path()));
        assert!(!path.exists());
        // A second clear: the file is already gone — no failure.
        clear_at(Some(path.as_path()));
        // No path at all: a no-op that does not panic.
        clear_at(None);
        // Neither does a store without a path.
        store_at(None, &auth(None));
    }

    #[test]
    fn the_expiry_checks_the_refresh_margin() {
        let expiring = auth(None);
        // Well ahead of the expiry: no refresh.
        assert!(!expiring.needs_refresh(1000 - REFRESH_MARGIN_SECS - 1));
        // Within the margin: refresh ahead of the expiry.
        assert!(expiring.needs_refresh(1000 - REFRESH_MARGIN_SECS));
        // Past it: stale beyond argument.
        assert!(expiring.needs_refresh(2000));
        // A non-expiring token never refreshes.
        let endless = GithubAuth {
            expires_at: None,
            ..auth(None)
        };
        assert!(!endless.needs_refresh(i64::MAX));
    }

    #[test]
    fn the_token_pair_computes_its_expiry() {
        let now = unix_now();
        let auth = GithubAuth::from_token(
            DeviceToken {
                access_token: SecretString::from("gho_short"),
                refresh_token: Some(SecretString::from("ghr_long")),
                expires_in: Some(28800),
            },
            Some(GithubUser {
                login: "octocat".to_owned(),
                avatar_url: Some("https://avatars.githubusercontent.com/u/1?v=4".to_owned()),
            }),
        );
        assert_eq!(auth.access_token.expose_secret(), "gho_short");
        assert_eq!(
            auth.refresh_token.as_ref().map(SecretString::expose_secret),
            Some("ghr_long")
        );
        let expires_at = auth.expires_at.expect("an expiry");
        assert!(expires_at >= now + 28800, "the lifetime stands ahead");
        // The account's face rides along: the login and the avatar.
        assert_eq!(auth.login.as_deref(), Some("octocat"));
        assert_eq!(
            auth.avatar_url.as_deref(),
            Some("https://avatars.githubusercontent.com/u/1?v=4")
        );
        // A token that cannot name its account carries no face at all.
        let endless = GithubAuth::from_token(
            DeviceToken {
                access_token: SecretString::from("gho_endless"),
                refresh_token: None,
                expires_in: None,
            },
            None,
        );
        assert_eq!(endless.expires_at, None);
        assert_eq!(endless.login, None);
        assert_eq!(endless.avatar_url, None);
    }

    #[test]
    fn a_store_written_before_the_avatar_field_reads_back() {
        // The avatar field joined the store additively: a file written
        // before it — no such key — reads back with none standing in.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(TOKEN_FILE);
        fs::write(
            &path,
            r#"{"access_token":"gho_old","refresh_token":null,"expires_at":null,"login":"octocat"}"#,
        )
        .expect("writes");
        let loaded = load_at(Some(path.as_path())).expect("the old store loads");
        assert_eq!(loaded.login.as_deref(), Some("octocat"));
        assert_eq!(loaded.avatar_url, None);
    }
}
