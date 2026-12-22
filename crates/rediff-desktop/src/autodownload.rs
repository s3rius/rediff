//! Language-server auto-download — the desktop's own supply of the
//! servers `config.default.toml` names.
//!
//! The registry ([`lsp.autodownload.toml`](../lsp.autodownload.toml),
//! embedded, not user-editable) maps a binary name — the `cmd[0]` of an
//! `[[lsp]]` entry — to where its current release comes from. Binary
//! entries carry one download URL per platform in their `links` table,
//! keyed `{platform}-{architecture}` over the names the OS itself
//! reports (`linux`, `macos`, `windows` × `x86_64`, `aarch64`) — each
//! URL literal except its `{version}` placeholder, which expands from
//! the entry's own pin; npm entries carry a package and an exact
//! version. A review whose diff touches a filetype whose server is
//! missing gets that server installed here, under the app's cache dir,
//! and the config's `cmd` rewritten to point at the managed copy.
//! Everything else — a server on `PATH`, an absolute `cmd[0]`, a name
//! the registry does not know — is left exactly as the user configured
//! it.
//!
//! The install root is `dirs::cache_dir()/rediff-desktop/lsp/`:
//! single-file binaries land in `bin/`, whole-tree servers (the ones
//! that need their payload beside the executable) in `tree/<name>/`,
//! npm packages in `npm/` — installed with the system npm under their
//! own `node_modules`, spawned as `node <the package's bin entry>` so
//! no `.cmd` shim is ever in the picture. `installed.json` records the
//! version of every managed install: when a newer rediff pins a newer
//! release, the drift is detected and the server reinstalled.
//!
//! Tree extraction preserves the unix permission bits the archives
//! declare: whole-tree servers execute binaries beside their launcher,
//! and a flat default mode would leave them unrunnable.
//!
//! [`ensure_for_diff`] runs on the review worker thread (it is driven
//! by that thread's tokio runtime); its blocking file work stays on
//! that dedicated thread, and its failures are notices, never review
//! failures — a server that cannot be installed simply does not run,
//! exactly as before the feature existed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures::channel::mpsc::UnboundedSender;
use rediff_core::config::{LSPConfig, RediffConfig};
use serde::Deserialize;

/// The embedded registry: one source of truth, shipped with the app.
const REGISTRY_TOML: &str = include_str!("../lsp.autodownload.toml");

/// The download's overall ceiling: generous enough for a slow link to
/// finish a large release asset, bounded enough that a hung connection
/// cannot pin the review worker forever.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(15);

/// The complete `links` key vocabulary: `{platform}-{architecture}`
/// over the platform and arch names the OS reports. Every key in every
/// registry entry must be one of these — a typo is a registry error,
/// not a silently dead platform.
const CANONICAL_KEYS: [&str; 6] = [
    "linux-x86_64",
    "linux-aarch64",
    "macos-x86_64",
    "macos-aarch64",
    "windows-x86_64",
    "windows-aarch64",
];

/// The one placeholder a link URL and a `bin` candidate may carry —
/// expanded from the entry's own version pin.
const VERSION_PLACEHOLDER: &str = "{version}";

/// A message the worker sends the review screen about an install: the
/// screen toasts the endings and puts the ongoing activity on the
/// status bar. Errors are the sticky kind; infos fade.
#[derive(Debug, Clone)]
pub enum Notice {
    /// Activity under way — the status bar's text, no toast. The
    /// screen puts it up until the install ends one way or the other.
    Busy(String),
    /// Something worth a toast but not worth sticking around for.
    Info(String),
    /// A failure the reviewer should see — copyable, sticky, like every
    /// other error in the app.
    Error(String),
}

impl Notice {
    /// Whether this notice is an error.
    pub const fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }

    /// The notice's text.
    pub fn message(&self) -> &str {
        match self {
            Self::Busy(message) | Self::Info(message) | Self::Error(message) => message,
        }
    }
}

// ----------------------------------------------------------------------
// The registry
// ----------------------------------------------------------------------

/// How a binary entry's archive is unpacked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    /// Extract the single matching member to `lsp/bin/<name>`.
    #[default]
    Binary,
    /// Extract the whole archive under `lsp/tree/<name>/` — for servers
    /// whose executable needs its payload beside it. `bin` then names
    /// the executable inside that tree.
    Tree,
}

/// One prebuilt-binary entry: a pinned version and one download URL per
/// platform it ships for.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinEntry {
    /// The binary the entry provides — matches `cmd[0]` of an `[[lsp]]`
    /// entry in the config, and names the installed file.
    pub name: String,
    /// The pinned release tag: what `installed.json` compares against
    /// to spot drift when a newer rediff ships a newer pin.
    pub version: String,
    /// `{platform}-{architecture}` → the literal download URL. A key
    /// this machine's key does not have means no build exists for it.
    pub links: BTreeMap<String, String>,
    /// The exact member path inside the archive to extract; without it,
    /// the first member whose file name (minus `.exe`) matches `name`
    /// wins.
    #[serde(default)]
    pub path: Option<String>,
    /// `binary` (default) or `tree`.
    #[serde(default)]
    pub layout: Layout,
    /// Tree layout: where the executable may live inside the extracted
    /// tree.
    #[serde(default)]
    pub bin: Option<TreeBin>,
}

/// Tree layout's `bin`: one path, or several candidates tried in
/// order. One release's archives differ in shape per platform — some
/// nest the whole tree under a versioned directory, some ship it
/// flat — so a single entry lists every shape its releases come in;
/// each candidate may carry `{version}`, expanded from the entry's own
/// pin.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TreeBin {
    /// A single path inside the tree.
    One(String),
    /// Several candidate paths, tried in order.
    Many(Vec<String>),
}

impl TreeBin {
    /// The candidates, in order.
    pub fn candidates(&self) -> &[String] {
        match self {
            Self::One(path) => std::slice::from_ref(path),
            Self::Many(paths) => paths,
        }
    }
}

/// One npm-package entry: the package, the exact version, and the
/// binary name it provides (which need not be the package's name).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpmEntry {
    /// The binary the entry provides — matches `cmd[0]` of an `[[lsp]]`
    /// entry in the config; the package's `bin` map carries it.
    pub name: String,
    /// The npm package name.
    pub package: String,
    /// The pinned exact version, installed as `package@version`.
    pub version: String,
}

/// One registry entry, either kind.
#[derive(Debug, Clone)]
pub enum Entry {
    /// A prebuilt release binary.
    Bin(BinEntry),
    /// An npm package.
    Npm(NpmEntry),
}

impl Entry {
    /// The binary name the entry provides.
    pub fn name(&self) -> &str {
        match self {
            Self::Bin(entry) => &entry.name,
            Self::Npm(entry) => &entry.name,
        }
    }

    /// The pinned version.
    pub fn version(&self) -> &str {
        match self {
            Self::Bin(entry) => &entry.version,
            Self::Npm(entry) => &entry.version,
        }
    }
}

/// The parsed registry: every entry of both kinds, in file order.
#[derive(Debug, Clone)]
pub struct Registry {
    entries: Vec<Entry>,
}

impl Registry {
    /// The embedded registry, validated.
    pub fn embedded() -> Result<Self, String> {
        Self::from_str(REGISTRY_TOML)
    }

    /// Parse and validate a registry document: no duplicated names
    /// across the two kinds, every `links` key canonical and the table
    /// non-empty, every tree entry carrying its `bin`.
    pub fn from_str(raw: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Document {
            lsp_autodownload: Section,
        }

        #[derive(Deserialize)]
        struct Section {
            #[serde(default)]
            bin: Vec<BinEntry>,
            #[serde(default)]
            npm: Vec<NpmEntry>,
        }

        let document: Document =
            toml::from_str(raw).map_err(|err| format!("the registry does not parse: {err}"))?;
        let section = document.lsp_autodownload;
        let mut entries: Vec<Entry> = Vec::with_capacity(section.bin.len() + section.npm.len());
        let mut names = BTreeSet::new();
        for entry in section.bin {
            if entry.version.is_empty() {
                return Err(format!("binary entry `{}` pins no version", entry.name));
            }
            if entry.links.is_empty() {
                return Err(format!("binary entry `{}` has no links", entry.name));
            }
            for (key, url) in &entry.links {
                if !CANONICAL_KEYS.contains(&key.as_str()) {
                    return Err(format!(
                        "binary entry `{}`: `{key}` is not a canonical links key \
                         ({{linux,macos,windows}}-{{x86_64,aarch64}})",
                        entry.name
                    ));
                }
                // `{version}` is the one placeholder a link may carry —
                // anything else with braces is a typo waiting to happen.
                if url.replace(VERSION_PLACEHOLDER, "").contains(['{', '}']) {
                    return Err(format!(
                        "binary entry `{}`: the link for `{key}` carries a \
                         placeholder other than `{{version}}`: {url}",
                        entry.name
                    ));
                }
            }
            if entry.layout == Layout::Tree {
                let Some(bin) = &entry.bin else {
                    return Err(format!(
                        "tree-layout entry `{}` carries no `bin`",
                        entry.name
                    ));
                };
                if bin.candidates().is_empty() {
                    return Err(format!(
                        "tree-layout entry `{}` carries no `bin` candidate",
                        entry.name
                    ));
                }
                for candidate in bin.candidates() {
                    if candidate.is_empty() {
                        return Err(format!(
                            "tree-layout entry `{}` carries an empty `bin` candidate",
                            entry.name
                        ));
                    }
                    // The placeholder rule a link's URL follows.
                    if candidate
                        .replace(VERSION_PLACEHOLDER, "")
                        .contains(['{', '}'])
                    {
                        return Err(format!(
                            "tree-layout entry `{}`: the `bin` candidate \
                             `{candidate}` carries a placeholder other than \
                             `{{version}}`",
                            entry.name
                        ));
                    }
                }
            }
            if !names.insert(entry.name.clone()) {
                return Err(format!("duplicate registry entry `{}`", entry.name));
            }
            entries.push(Entry::Bin(entry));
        }
        for entry in section.npm {
            if entry.version.is_empty() {
                return Err(format!("npm entry `{}` pins no version", entry.name));
            }
            if !names.insert(entry.name.clone()) {
                return Err(format!("duplicate registry entry `{}`", entry.name));
            }
            entries.push(Entry::Npm(entry));
        }
        Ok(Self { entries })
    }

    /// The entry providing `name`, if the registry knows it.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.name() == name)
    }

    /// Every entry, in file order.
    #[cfg(test)]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
}

/// This machine's `links` key — `{platform}-{architecture}` over the
/// names the OS itself reports — or `None` on a platform the registry
/// vocabulary does not cover (where nothing can resolve, by design).
fn platform_arch_key() -> Option<String> {
    let platform = match std::env::consts::OS {
        "linux" | "macos" | "windows" => std::env::consts::OS,
        _ => return None,
    };
    Some(format!("{platform}-{}", std::env::consts::ARCH))
}

// ----------------------------------------------------------------------
// The install tree
// ----------------------------------------------------------------------

/// `dirs::cache_dir()/rediff-desktop/lsp` — `None` when the cache dir
/// cannot be determined (no `HOME`), which disables the feature for the
/// run: without a place to install, nothing can be ensured.
fn lsp_root() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("lsp"))
}

/// The installed single-file binary's path — `.exe`-suffixed on
/// windows, where the rewrite spawns it by absolute path.
fn installed_binary(root: &Path, name: &str) -> PathBuf {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    root.join("bin").join(file)
}

/// A tree-layout server's extraction root.
fn tree_root(root: &Path, name: &str) -> PathBuf {
    root.join("tree").join(name)
}

/// The npm prefix: its `node_modules` holds every package.
fn npm_root(root: &Path) -> PathBuf {
    root.join("npm")
}

/// Where the version marker lives.
fn marker_path(root: &Path) -> PathBuf {
    root.join("installed.json")
}

/// The recorded versions of the managed installs, `name` → version.
/// Advisory state: the files on disk decide whether an install still
/// counts, the marker only tells a current install from a stale one.
#[derive(Debug, Default, serde::Serialize, Deserialize)]
pub struct Installed(BTreeMap<String, String>);

impl Installed {
    /// The marker under `root`; a missing or corrupt file reads as
    /// nothing installed — the worst case is one redundant download.
    fn load(root: &Path) -> Self {
        fs::read_to_string(marker_path(root))
            .ok()
            .and_then(|raw| match serde_json::from_str(&raw) {
                Ok(installed) => Some(installed),
                Err(err) => {
                    tracing::warn!(
                        "the installed marker is corrupt, treating nothing as installed: {err}"
                    );
                    None
                }
            })
            .unwrap_or_default()
    }

    /// Record `name` at `version`.
    fn record(&mut self, name: &str, version: &str) {
        self.0.insert(name.to_owned(), version.to_owned());
    }

    /// The recorded version of `name`, if any.
    fn version_of(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Write the marker atomically — a temp file renamed over the
    /// target, the same rule the config and comments writes follow.
    fn save(&self, root: &Path) -> Result<(), InstallError> {
        let raw = serde_json::to_string_pretty(self)
            .map_err(|err| InstallError::Marker(err.to_string()))?;
        let parent = root.join("bin");
        fs::create_dir_all(&parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(InstallError::Io)?;
        tmp.write_all(raw.as_bytes())?;
        tmp.persist(marker_path(root))
            .map_err(|err| InstallError::Io(err.error))?;
        Ok(())
    }
}

/// The first `program` (with `.exe`/`.cmd` variants on windows) inside
/// a `PATH` value — the availability probe behind "the user installed
/// it themselves" and the npm/node requirement.
fn find_on_path_in(program: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let mut candidates = vec![program.to_owned()];
    if cfg!(windows) {
        candidates.push(format!("{program}.exe"));
        candidates.push(format!("{program}.cmd"));
    }
    std::env::split_paths(path).find_map(|dir| {
        candidates
            .iter()
            .map(|candidate| dir.join(candidate))
            .find(|candidate| candidate.is_file())
    })
}

/// `find_on_path_in` against the real `PATH`.
fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_on_path_in(program, &path)
}

// ----------------------------------------------------------------------
// Archives
// ----------------------------------------------------------------------

/// The container an asset arrives in, read off the URL's suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Archive {
    /// The bytes are the binary.
    Raw,
    /// One gzip-compressed file: the binary itself.
    Gz,
    TarGz,
    TarXz,
    Zip,
}

impl Archive {
    /// Detect the container from the URL's path suffix (query and
    /// fragment stripped). The path is lowercased first, so the
    /// case-sensitive suffix comparisons below are exact by
    /// construction — hence the allow.
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    fn of_url(url: &str) -> Self {
        let path = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .to_ascii_lowercase();
        if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
            Self::TarGz
        } else if path.ends_with(".tar.xz") {
            Self::TarXz
        } else if path.ends_with(".zip") || path.ends_with(".sit") {
            // JetBrains ships the kotlin-server macOS assets as zips
            // wearing a `.sit` extension — their own unpacker treats
            // them as zips, and so does the suffix rule here.
            Self::Zip
        } else if path.ends_with(".gz") {
            Self::Gz
        } else {
            Self::Raw
        }
    }
}

/// Fetch `url` into memory: release assets are at most a hundred
/// megabytes, and every container below decodes from a slice anyway.
async fn download(url: &str) -> Result<Vec<u8>, InstallError> {
    let client = reqwest::Client::builder()
        .user_agent(format!("rediff-desktop/{}", env!("CARGO_PKG_VERSION")))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|err| InstallError::Download {
            url: url.to_owned(),
            source: err,
        })?;
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| InstallError::Download {
            url: url.to_owned(),
            source: err,
        })?;
    Ok(response
        .bytes()
        .await
        .map_err(|err| InstallError::Download {
            url: url.to_owned(),
            source: err,
        })?
        .to_vec())
}

/// The binary out of a single-member archive: `Raw` and `Gz` are the
/// bytes themselves (the latter gunzipped), the containers carry a
/// member chosen by the entry's `path` or by name — the first member
/// whose file name, minus a `.exe` suffix, equals `name`.
fn extract_member(
    bytes: &[u8],
    archive: Archive,
    entry: &BinEntry,
) -> Result<Vec<u8>, InstallError> {
    match archive {
        Archive::Raw => Ok(bytes.to_vec()),
        Archive::Gz => gunzip(bytes),
        Archive::TarGz => {
            let decoder = flate2::read::GzDecoder::new(io::Cursor::new(bytes));
            pick_from_tar(decoder, entry)
        }
        Archive::TarXz => {
            #[cfg(unix)]
            {
                let decoder = xz2::read::XzDecoder::new(io::Cursor::new(bytes));
                pick_from_tar(decoder, entry)
            }
            #[cfg(not(unix))]
            {
                let _ = bytes;
                Err(InstallError::ArchiveUnsupported)
            }
        }
        Archive::Zip => pick_from_zip(bytes, entry),
    }
}

/// Decompress a whole single-file gzip archive.
fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, InstallError> {
    let mut decoder = flate2::read::GzDecoder::new(io::Cursor::new(bytes));
    let mut out = Vec::new();
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

/// Whether a tar/zip member is the entry's binary: the exact `path`
/// when the entry names one, otherwise the file-name match.
fn is_member(entry: &BinEntry, member: &Path) -> bool {
    if let Some(path) = &entry.path {
        return member == Path::new(path.as_str());
    }
    let Some(file_name) = member.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let stem = file_name.strip_suffix(".exe").unwrap_or(file_name);
    stem == entry.name
}

fn pick_from_tar<R: Read>(reader: R, entry: &BinEntry) -> Result<Vec<u8>, InstallError> {
    let mut archive = tar::Archive::new(reader);
    for item in archive.entries()? {
        let mut item = item?;
        if !matches!(item.header().entry_type(), tar::EntryType::Regular) {
            continue;
        }
        let path = item.path()?;
        if !is_member(entry, &path) {
            continue;
        }
        let mut out = Vec::new();
        item.read_to_end(&mut out)?;
        return Ok(out);
    }
    Err(InstallError::NoMember {
        name: entry.name.clone(),
    })
}

fn pick_from_zip(bytes: &[u8], entry: &BinEntry) -> Result<Vec<u8>, InstallError> {
    let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes))?;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        if !file.is_file() {
            continue;
        }
        if !is_member(entry, Path::new(file.name())) {
            continue;
        }
        let mut out = Vec::new();
        file.read_to_end(&mut out)?;
        return Ok(out);
    }
    Err(InstallError::NoMember {
        name: entry.name.clone(),
    })
}

/// Extract a whole archive under `dest` for a tree-layout server.
/// Members that do not normalize inside `dest` — absolute paths, `..`
/// segments — are skipped: the archive comes off a network and the
/// extraction root is the app's own cache.
fn extract_tree(bytes: &[u8], archive: Archive, dest: &Path) -> Result<(), InstallError> {
    if !matches!(archive, Archive::TarGz | Archive::TarXz | Archive::Zip) {
        return Err(InstallError::TreeNeedsArchive);
    }
    fs::remove_dir_all(dest).ok();
    fs::create_dir_all(dest)?;
    match archive {
        Archive::TarGz => {
            let decoder = flate2::read::GzDecoder::new(io::Cursor::new(bytes));
            unpack_tar(tar::Archive::new(decoder), dest)?;
        }
        Archive::TarXz => {
            #[cfg(unix)]
            {
                let decoder = xz2::read::XzDecoder::new(io::Cursor::new(bytes));
                unpack_tar(tar::Archive::new(decoder), dest)?;
            }
            #[cfg(not(unix))]
            {
                let _ = (bytes, dest);
                return Err(InstallError::ArchiveUnsupported);
            }
        }
        Archive::Zip => unpack_zip(bytes, dest)?,
        Archive::Raw | Archive::Gz => unreachable!("filtered above"),
    }
    Ok(())
}

/// Write every regular file of a tar archive under `dest`, sanitizing
/// each member path and preserving the mode the member declares.
/// Directory entries are created implicitly by their files; symlinks
/// and other special members are skipped — counted, not silent — the
/// archives' links are license deduplication, and a link target off
/// the network is another door the member sanitizer would have to
/// police.
fn unpack_tar<R: Read>(mut archive: tar::Archive<R>, dest: &Path) -> Result<(), InstallError> {
    let mut skipped = 0;
    for item in archive.entries()? {
        let mut item = item?;
        let member = item.path()?.into_owned();
        let entry_type = item.header().entry_type();
        if !matches!(entry_type, tar::EntryType::Regular) {
            if !matches!(entry_type, tar::EntryType::Directory) {
                skipped += 1;
            }
            continue;
        }
        let Some(target) = sanitize_member(dest, &member) else {
            tracing::warn!("skipping unsafe archive member `{}`", member.display());
            continue;
        };
        let mode = item.header().mode().ok();
        write_member(&mut item, &target, mode)?;
    }
    if skipped > 0 {
        tracing::warn!("skipped {skipped} symlink or special archive members");
    }
    Ok(())
}

/// Write every file of a zip archive under `dest`, sanitizing each
/// member path and preserving the unix mode the member declares, when
/// it carries one. Non-file members — directory entries and symlinks —
/// are skipped; symlinks are counted, not silent, as in `unpack_tar`.
fn unpack_zip(bytes: &[u8], dest: &Path) -> Result<(), InstallError> {
    let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes))?;
    let mut skipped = 0;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let mode = file.unix_mode();
        if !file.is_file() {
            // `S_IFLNK` without pulling in libc: the mode's file-type
            // bits mark a symlink.
            if mode.is_some_and(|m| (m & 0o170_000) == 0o120_000) {
                skipped += 1;
            }
            continue;
        }
        let member = Path::new(file.name()).to_path_buf();
        let Some(target) = sanitize_member(dest, &member) else {
            tracing::warn!("skipping unsafe archive member `{}`", member.display());
            continue;
        };
        write_member(&mut file, &target, mode)?;
    }
    if skipped > 0 {
        tracing::warn!("skipped {skipped} symlink archive members");
    }
    Ok(())
}

/// Read `reader` to the end and write it to `target`, creating the
/// parent directories on the way. The member's declared unix mode —
/// when the archive carries one — lands on the file as permission
/// bits: tree servers execute binaries beside their launcher (the
/// kotlin-server tree runs helpers of its bundled JBR), and the flat
/// mode `fs::write` defaults to would leave them unrunnable.
fn write_member<R: Read>(
    mut reader: R,
    target: &Path,
    mode: Option<u32>,
) -> Result<(), InstallError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    fs::write(target, out)?;
    set_member_mode(target, mode)?;
    Ok(())
}

/// Apply the permission bits of the mode a member declared. Only the
/// permission bits travel: an archive off the network must not be able
/// to hand the app's cache setuid, setgid or sticky bits.
#[cfg(unix)]
fn set_member_mode(target: &Path, mode: Option<u32>) -> Result<(), InstallError> {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(mode) = mode else {
        return Ok(());
    };
    fs::set_permissions(target, fs::Permissions::from_mode(mode & 0o777))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_member_mode(_target: &Path, _mode: Option<u32>) -> Result<(), InstallError> {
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

/// The tree-layout server's executable inside `dest`: the first
/// candidate that exists, each expanded from the entry's `{version}`
/// pin, with a `.exe` fallback on windows, where the archive's member
/// carries the suffix and the registry does not.
fn resolve_tree_bin(dest: &Path, bin: &TreeBin, version: &str) -> Option<PathBuf> {
    for candidate in bin.candidates() {
        let candidate = candidate.replace(VERSION_PLACEHOLDER, version);
        let direct = dest.join(&candidate);
        if direct.is_file() {
            return Some(direct);
        }
        if cfg!(windows) {
            let executable = dest.join(format!("{candidate}.exe"));
            if executable.is_file() {
                return Some(executable);
            }
        }
    }
    None
}

/// Make an installed binary executable (unix); a no-op on windows.
#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), InstallError> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    Ok(fs::set_permissions(path, permissions)?)
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), InstallError> {
    Ok(())
}

// ----------------------------------------------------------------------
// npm
// ----------------------------------------------------------------------

/// An npm package's manifest, as far as the bin resolution goes:
/// `bin` is either one path (a single-binary package) or a map of
/// binary name → path.
#[derive(Debug, Deserialize)]
struct NpmManifest {
    #[serde(default)]
    bin: Option<NpmBin>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum NpmBin {
    One(String),
    Many(BTreeMap<String, String>),
}

impl NpmBin {
    /// The declared path of `name`: the map's entry for it, or the
    /// single path when the package declares exactly one binary.
    fn entry_for(&self, name: &str) -> Option<&str> {
        match self {
            Self::One(path) => Some(path.as_str()),
            Self::Many(map) => map.get(name).map(String::as_str),
        }
    }
}

/// What a finished install leaves behind for the config rewrite.
enum Placement {
    /// An executable, ready to become `cmd[0]`.
    Binary(PathBuf),
    /// An npm package: the `node` interpreter and the package's JS bin
    /// entry — the command spawns as `node <entry> …args`.
    Npm { node: PathBuf, js: PathBuf },
}

/// Install an npm entry under the app's own prefix and resolve its bin.
/// The system npm does the installing (its registry access, cache and
/// integrity checks come for free); rediff only owns the prefix and the
/// resolution of the binary the config expects.
async fn install_npm(entry: &NpmEntry, root: &Path) -> Result<Placement, InstallError> {
    let npm = find_on_path("npm").ok_or(InstallError::MissingNode {
        name: entry.name.clone(),
    })?;
    let node = find_on_path("node").ok_or(InstallError::MissingNode {
        name: entry.name.clone(),
    })?;
    let prefix = npm_root(root);
    fs::create_dir_all(&prefix)?;
    let spec = format!("{}@{}", entry.package, entry.version);
    let prefix_arg = prefix
        .to_str()
        .ok_or_else(|| InstallError::NonUtf8Path(prefix.clone()))?
        .to_owned();
    let output = tokio::process::Command::new(npm)
        .arg("install")
        .args([
            "--prefix",
            &prefix_arg,
            "--no-audit",
            "--no-fund",
            "--loglevel=error",
        ])
        .arg(&spec)
        .stdin(Stdio::null())
        .output()
        .await?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        let detail = if detail.is_empty() {
            output
                .status
                .code()
                .map_or_else(|| "unknown failure".to_owned(), |code| code.to_string())
        } else {
            detail.chars().take(500).collect::<String>()
        };
        return Err(InstallError::NpmFailed {
            package: entry.package.clone(),
            detail,
        });
    }
    // The package's manifest tells where its binary lives.
    let package_dir = prefix.join("node_modules").join(&entry.package);
    let manifest_path = package_dir.join("package.json");
    let raw = fs::read_to_string(&manifest_path).map_err(|err| InstallError::Manifest {
        package: entry.package.clone(),
        detail: err.to_string(),
    })?;
    let manifest: NpmManifest =
        serde_json::from_str(&raw).map_err(|err| InstallError::Manifest {
            package: entry.package.clone(),
            detail: err.to_string(),
        })?;
    let Some(bin) = manifest
        .bin
        .as_ref()
        .and_then(|bin| bin.entry_for(&entry.name))
    else {
        return Err(InstallError::NoBin {
            package: entry.package.clone(),
            name: entry.name.clone(),
        });
    };
    Ok(Placement::Npm {
        node,
        js: package_dir.join(bin),
    })
}

// ----------------------------------------------------------------------
// The install itself
// ----------------------------------------------------------------------

/// The link URL with its `{version}` placeholder expanded from the
/// entry's own pin — parse-time validation guarantees `{version}` is
/// the only placeholder a link can carry, so a plain replace is all
/// the templating there is.
fn expand_version(entry: &BinEntry, url: &str) -> String {
    url.replace(VERSION_PLACEHOLDER, &entry.version)
}

/// Install one binary entry: fetch this platform's link, unpack,
/// place. The layout decides where the bytes land — a single file
/// under `bin/`, or the whole tree under `tree/<name>/` with its
/// executable resolved inside.
async fn install_binary(entry: &BinEntry, root: &Path) -> Result<Placement, InstallError> {
    let no_build = || InstallError::NoBuild {
        name: entry.name.clone(),
        platform: std::env::consts::OS.to_owned(),
        architecture: std::env::consts::ARCH.to_owned(),
    };
    let url = platform_arch_key()
        .as_deref()
        .and_then(|key| entry.links.get(key))
        .map(|url| expand_version(entry, url))
        .ok_or_else(no_build)?;
    let bytes = download(&url).await?;
    let archive = Archive::of_url(&url);
    match entry.layout {
        Layout::Binary => {
            let member = extract_member(&bytes, archive, entry)?;
            let target = installed_binary(root, &entry.name);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, member)?;
            make_executable(&target)?;
            Ok(Placement::Binary(target))
        }
        Layout::Tree => {
            let bin = entry.bin.as_ref().ok_or_else(|| InstallError::NoMember {
                name: entry.name.clone(),
            })?;
            let dest = tree_root(root, &entry.name);
            extract_tree(&bytes, archive, &dest)?;
            let target =
                resolve_tree_bin(&dest, bin, &entry.version).ok_or(InstallError::NoMember {
                    name: entry.name.clone(),
                })?;
            make_executable(&target)?;
            Ok(Placement::Binary(target))
        }
    }
}

/// Install one registry entry — whichever kind it is.
async fn install(entry: &Entry, root: &Path) -> Result<Placement, InstallError> {
    match entry {
        Entry::Bin(bin) => install_binary(bin, root).await,
        Entry::Npm(npm) => install_npm(npm, root).await,
    }
}

/// Whether the managed install of `entry` is current: the marker
/// records the pinned version *and* the files are still there (the
/// cache dir can be swept under the app's feet).
fn managed_current(entry: &Entry, root: &Path, installed: &Installed) -> bool {
    if installed.version_of(entry.name()) != Some(entry.version()) {
        return false;
    }
    match entry {
        Entry::Bin(bin) => match bin.layout {
            Layout::Binary => installed_binary(root, &bin.name).is_file(),
            Layout::Tree => bin.bin.as_ref().is_some_and(|paths| {
                resolve_tree_bin(&tree_root(root, &bin.name), paths, &bin.version).is_some()
            }),
        },
        Entry::Npm(npm) => npm_root(root)
            .join("node_modules")
            .join(&npm.package)
            .join("package.json")
            .is_file(),
    }
}

/// Where a current managed install lives, without installing anything:
/// the binary's path, or the npm package's `node` + bin entry.
fn placement_of_current(entry: &Entry, root: &Path) -> Option<Placement> {
    match entry {
        Entry::Bin(bin) => match bin.layout {
            Layout::Binary => Some(Placement::Binary(installed_binary(root, &bin.name))),
            Layout::Tree => bin
                .bin
                .as_ref()
                .and_then(|paths| {
                    resolve_tree_bin(&tree_root(root, &bin.name), paths, &bin.version)
                })
                .map(Placement::Binary),
        },
        Entry::Npm(npm) => {
            let prefix = npm_root(root);
            let package_dir = prefix.join("node_modules").join(&npm.package);
            let node = find_on_path("node")?;
            // The bin entry is read back from the installed manifest —
            // the same resolution the install itself performed.
            let raw = fs::read_to_string(package_dir.join("package.json")).ok()?;
            let manifest: NpmManifest = serde_json::from_str(&raw).ok()?;
            let bin = manifest
                .bin
                .as_ref()
                .and_then(|bin| bin.entry_for(&npm.name))?;
            Some(Placement::Npm {
                node,
                js: package_dir.join(bin),
            })
        }
    }
}

/// Point the config entry at the managed install: a binary's `cmd[0]`
/// becomes the executable's absolute path; an npm package's command
/// becomes `node <bin entry>` with the entry's own arguments kept.
fn rewrite(entry: &mut LSPConfig, placement: Placement) {
    match placement {
        Placement::Binary(path) => {
            if let Some(first) = entry.cmd.first_mut() {
                *first = path.to_string_lossy().into_owned();
            }
        }
        Placement::Npm { node, js } => {
            let mut cmd = vec![
                node.to_string_lossy().into_owned(),
                js.to_string_lossy().into_owned(),
            ];
            cmd.extend(entry.cmd.iter().skip(1).cloned());
            entry.cmd = cmd;
        }
    }
}

// ----------------------------------------------------------------------
// The ensure flow
// ----------------------------------------------------------------------

/// The filetype of a repo-relative path — its last dotted segment.
fn extension_of(path: &str) -> Option<&str> {
    let name = path.rsplit_once('/').map_or(path, |(_, last)| last);
    let (stem, extension) = name.rsplit_once('.')?;
    (!stem.is_empty()).then_some(extension)
}

/// Ensure every language server this review needs: for each
/// `[lsp.<name>]` entry whose extensions the changed files carry,
/// make its binary runnable — leave the user's own installs alone,
/// install (or reinstall) the registry's managed copies, rewrite the
/// entry's `cmd` to point at what is on disk. Best-effort by
/// contract: a failed install is a notice on the `notices` channel
/// and the entry stays as it was — the core degrades that server's
/// files to mechanical, exactly the pre-feature behaviour. The
/// caller rebuilds its splitters when a `cmd` actually changes.
pub async fn ensure_for_diff(
    config: &mut RediffConfig,
    file_names: &[String],
    notices: &UnboundedSender<Notice>,
) {
    let Some(root) = lsp_root() else {
        tracing::warn!("the cache directory is unknown — language-server auto-download is off");
        return;
    };
    let registry = match Registry::embedded() {
        Ok(registry) => registry,
        Err(err) => {
            tracing::warn!("the auto-download registry is unusable: {err}");
            return;
        }
    };
    let mut installed = Installed::load(&root);
    let extensions: BTreeSet<String> = file_names
        .iter()
        .filter_map(|name| extension_of(name).map(str::to_owned))
        .collect();
    let mut handled = BTreeSet::new();
    for entry in config.lsp.values_mut() {
        let Some(binary) = entry.cmd.first().cloned() else {
            continue;
        };
        if !entry
            .file_extensions
            .iter()
            .any(|ext| extensions.contains(ext.trim_start_matches('.')))
        {
            continue;
        }
        // One install per binary, however many files its entry covers.
        if !handled.insert(binary.clone()) {
            continue;
        }
        ensure_entry(entry, &binary, &registry, &root, &mut installed, notices).await;
    }
}

/// One entry's ensure: decide between leaving it, installing it, and
/// rewriting it — in that order of preference.
async fn ensure_entry(
    entry: &mut LSPConfig,
    binary: &str,
    registry: &Registry,
    root: &Path,
    installed: &mut Installed,
    notices: &UnboundedSender<Notice>,
) {
    // An absolute `cmd[0]` that exists is the user's own business.
    if Path::new(binary).is_absolute() && Path::new(binary).exists() {
        return;
    }
    // So is a bare name their `PATH` resolves: the user installed it
    // themselves, and rediff does not second-guess that.
    if find_on_path(binary).is_some() {
        return;
    }
    // No registry recipe means no auto-install — the core's existing
    // skip-with-warning path handles it from here on.
    let Some(reg_entry) = registry.get(binary) else {
        return;
    };
    // A current managed copy stands: point the entry at it and done.
    if managed_current(reg_entry, root, installed) {
        if let Some(placement) = placement_of_current(reg_entry, root) {
            rewrite(entry, placement);
        }
        return;
    }
    // Otherwise install it; the status bar carries the activity while
    // it runs, and the notices channel carries how it ended.
    let _ = notices.unbounded_send(Notice::Busy(format!("Downloading `{}`…", reg_entry.name())));
    match install(reg_entry, root).await {
        Ok(placement) => {
            installed.record(reg_entry.name(), reg_entry.version());
            if let Err(err) = installed.save(root) {
                tracing::warn!("the installed marker could not be saved: {err}");
            }
            rewrite(entry, placement);
            let _ = notices.unbounded_send(Notice::Info(format!(
                "installed `{}` {}",
                reg_entry.name(),
                reg_entry.version()
            )));
        }
        Err(err) => {
            let _ = notices.unbounded_send(Notice::Error(format!(
                "could not install `{}`: {err}",
                reg_entry.name()
            )));
            tracing::warn!("the install of `{}` failed: {err}", reg_entry.name());
        }
    }
}

// ----------------------------------------------------------------------
// Errors
// ----------------------------------------------------------------------

/// Everything an install can fail with. The messages are reviewer-
/// facing: they surface as toasts, so they name the server, the
/// platform and the fix rather than the plumbing.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    /// The registry carries no link for this machine's platform.
    #[error("`{name}` has no build for {platform}-{architecture}")]
    NoBuild {
        name: String,
        platform: String,
        architecture: String,
    },
    /// The fetch failed — DNS, TLS, status, timeout.
    #[error("cannot download `{url}`: {source}")]
    Download {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    /// The archive arrived but carries no member matching the name.
    #[error("`{name}`: the downloaded archive carries no `{name}` binary")]
    NoMember { name: String },
    /// A container this platform cannot decode — the `tar.xz` assets
    /// have no decoder off unix, where every release ships the zips.
    #[error("this platform cannot decode the archive's compression")]
    #[cfg(not(unix))]
    ArchiveUnsupported,
    /// A tree-layout entry fetched something that is not a tree.
    #[error("a tree-layout entry needs a tar or zip archive; the asset is not one")]
    TreeNeedsArchive,
    /// npm and Node.js are both absent — the notice tells the user to
    /// install Node.js or the server manually.
    #[error(
        "`{name}` needs npm and Node.js on PATH — neither was found; install Node.js, or `{name}` manually"
    )]
    MissingNode { name: String },
    /// npm ran and failed.
    #[error("npm could not install `{package}`: {detail}")]
    NpmFailed { package: String, detail: String },
    /// The package declares no bin of the expected name.
    #[error("the package `{package}` declares no binary named `{name}`")]
    NoBin { package: String, name: String },
    /// A path the OS or the UTF-8 boundary refused.
    #[error("`{}` cannot be expressed as a UTF-8 path", .0.display())]
    NonUtf8Path(PathBuf),
    /// Filesystem or process work failed — including npm itself failing
    /// to spawn.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A zip archive could not be read — corrupt download, or a
    /// container the crate refuses.
    #[error("the zip archive could not be read: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// The marker could not be serialized.
    #[error("the installed marker could not be serialized: {0}")]
    Marker(String),
    /// A package manifest could not be read or parsed.
    #[error("the manifest of `{package}` could not be read: {detail}")]
    Manifest { package: String, detail: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A binary entry with the given links, for the fixture tests.
    fn bin_entry(name: &str, links: &[(&str, &str)]) -> BinEntry {
        BinEntry {
            name: name.to_owned(),
            version: "1".to_owned(),
            links: links
                .iter()
                .map(|(key, url)| ((*key).to_owned(), (*url).to_owned()))
                .collect(),
            path: None,
            layout: Layout::default(),
            bin: None,
        }
    }

    #[test]
    fn the_embedded_registry_parses_and_validates() {
        let registry = Registry::embedded().expect("the embedded registry is valid");
        let mut names = BTreeSet::new();
        for entry in registry.entries() {
            assert!(
                names.insert(entry.name()),
                "`{}` appears twice",
                entry.name()
            );
            assert!(
                !entry.version().is_empty(),
                "`{}` pins no version",
                entry.name()
            );
        }
        assert!(registry.entries().len() >= 20, "the fleet is intact");
    }

    #[test]
    fn every_entry_names_a_binary_the_default_config_routes() {
        // The registry's contract with `config.default.toml`: every
        // entry's `name` is some `[[lsp]]` entry's `cmd[0]`, or the
        // auto-download can never fire for it.
        let raw = include_str!("../../../config.default.toml");
        let config: RediffConfig = toml::from_str(raw).expect("the default config parses");
        let binaries: BTreeSet<String> = config
            .lsp
            .values()
            .filter_map(|entry| entry.cmd.first().cloned())
            .collect();
        let registry = Registry::embedded().expect("the embedded registry is valid");
        for entry in registry.entries() {
            assert!(
                binaries.contains(entry.name()),
                "`{}` matches no [[lsp]] cmd[0] in config.default.toml",
                entry.name()
            );
        }
    }

    #[test]
    fn the_platform_key_is_always_canonical() {
        // Whatever machine runs the tests: the key the lookup builds
        // is either absent (an exotic OS) or one of the six the
        // registry validation accepts.
        if let Some(key) = platform_arch_key() {
            assert!(
                CANONICAL_KEYS.contains(&key.as_str()),
                "{key} is not canonical"
            );
        }
    }

    #[test]
    fn validation_rejects_the_shapes_that_cannot_work() {
        // A non-canonical links key — the `x84-64` typo class.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x84-64\" = \"https://x\"\n",
        )
        .expect_err("a typo'd key is rejected");
        assert!(err.contains("linux-x84-64"), "{err}");

        // The same name under both kinds.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x\"\n\
             [[lsp_autodownload.npm]]\nname = \"t\"\npackage = \"t\"\nversion = \"1\"\n",
        )
        .expect_err("a duplicate name is rejected");
        assert!(err.contains("duplicate"), "{err}");

        // A tree layout without its executable.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\nlayout = \"tree\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x\"\n",
        )
        .expect_err("a tree without `bin` is rejected");
        assert!(err.contains("bin"), "{err}");

        // Empty links: nothing could ever resolve.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\n\
             [lsp_autodownload.bin.links]\n",
        )
        .expect_err("empty links are rejected");
        assert!(err.contains("no links"), "{err}");

        // A placeholder other than `{version}`.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x/{platform}\"\n",
        )
        .expect_err("a foreign placeholder is rejected");
        assert!(err.contains("placeholder"), "{err}");

        // An empty pin: nothing to substitute, no drift to detect.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x/t\"\n",
        )
        .expect_err("an empty version is rejected");
        assert!(err.contains("version"), "{err}");

        // A tree layout whose candidate list is empty.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\nlayout = \"tree\"\n\
             bin = []\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x\"\n",
        )
        .expect_err("an empty candidate list is rejected");
        assert!(err.contains("bin"), "{err}");

        // A placeholder other than `{version}` in a `bin` candidate —
        // the same typo class a link's URL guards against.
        let err = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"1\"\nlayout = \"tree\"\n\
             bin = [\"{platform}/tool\"]\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x\"\n",
        )
        .expect_err("a foreign placeholder in `bin` is rejected");
        assert!(err.contains("placeholder"), "{err}");
    }

    #[test]
    fn the_version_placeholder_expands_from_the_entry_pin() {
        let registry = Registry::from_str(
            "[[lsp_autodownload.bin]]\nname = \"t\"\nversion = \"9.9\"\n\
             [lsp_autodownload.bin.links]\n\"linux-x86_64\" = \"https://x/v{version}/t-{version}.tar.gz\"\n",
        )
        .expect("the fixture parses");
        let Some(Entry::Bin(entry)) = registry.get("t") else {
            panic!("the fixture entry is missing");
        };
        let link = entry.links.get("linux-x86_64").expect("the key");
        assert_eq!(expand_version(entry, link), "https://x/v9.9/t-9.9.tar.gz");
    }

    #[test]
    fn the_archive_container_is_read_off_the_url_suffix() {
        assert_eq!(Archive::of_url("https://x/tool-1.0.zip"), Archive::Zip);
        // The kotlin-server macOS assets are zips wearing a `.sit`
        // extension.
        assert_eq!(
            Archive::of_url("https://x/kotlin-server-1.0.sit"),
            Archive::Zip
        );
        assert_eq!(Archive::of_url("https://x/tool.tar.gz"), Archive::TarGz);
        assert_eq!(Archive::of_url("https://x/tool.tgz"), Archive::TarGz);
        assert_eq!(Archive::of_url("https://x/tool.tar.xz"), Archive::TarXz);
        assert_eq!(Archive::of_url("https://x/tool.gz"), Archive::Gz);
        assert_eq!(Archive::of_url("https://x/tool"), Archive::Raw);
    }

    #[test]
    fn the_tree_bin_resolves_either_archive_shape() {
        let fixtures = Fixtures::new();
        let root = fixtures.dir.path();

        // The nested shape — an archive carrying everything under a
        // versioned top directory; the candidate's `{version}` expands
        // from the entry's pin.
        let nested = root.join("nested");
        fixtures.write("nested/kotlin-server-9.9/bin/tool", b"x");
        let candidates = TreeBin::Many(vec![
            "kotlin-server-{version}/bin/tool".to_owned(),
            "bin/tool".to_owned(),
        ]);
        assert_eq!(
            resolve_tree_bin(&nested, &candidates, "9.9"),
            Some(nested.join("kotlin-server-9.9/bin/tool"))
        );

        // The flat shape — the first candidate misses, the second hits.
        let flat = root.join("flat");
        fixtures.write("flat/bin/tool", b"x");
        assert_eq!(
            resolve_tree_bin(&flat, &candidates, "9.9"),
            Some(flat.join("bin/tool"))
        );

        // A single path is one candidate.
        let single = TreeBin::One("bin/tool".to_owned());
        assert_eq!(
            resolve_tree_bin(&flat, &single, "9.9"),
            Some(flat.join("bin/tool"))
        );

        // Nothing matches: no executable, not a wrong file.
        assert_eq!(resolve_tree_bin(root, &single, "9.9"), None);
    }

    /// A fixture tree for the extraction tests: one file per kind.
    struct Fixtures {
        dir: tempfile::TempDir,
    }

    impl Fixtures {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().expect("tempdir"),
            }
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.dir.path().join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("parents");
            }
            fs::write(&path, contents).expect("write");
            path
        }

        fn tar_gz(&self, members: &[(&str, &[u8])]) -> Vec<u8> {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            {
                let mut builder = tar::Builder::new(&mut encoder);
                // The member keeps its given path — nested names ride
                // through untouched.
                for (name, contents) in members {
                    let path = self.write(name, contents);
                    builder.append_path_with_name(path, name).expect("append");
                }
                builder.finish().expect("finish");
            }
            encoder.finish().expect("finish")
        }

        /// A tar.gz whose members carry the given unix modes — the
        /// modes `append_path_with_name` reads off the files on disk.
        #[cfg(unix)]
        fn tar_gz_with_modes(&self, members: &[(&str, &[u8], u32)]) -> Vec<u8> {
            use std::os::unix::fs::PermissionsExt as _;
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            {
                let mut builder = tar::Builder::new(&mut encoder);
                for (name, contents, mode) in members {
                    let path = self.write(name, contents);
                    fs::set_permissions(&path, fs::Permissions::from_mode(*mode)).expect("mode");
                    builder.append_path_with_name(path, name).expect("append");
                }
                builder.finish().expect("finish");
            }
            encoder.finish().expect("finish")
        }

        fn zip(&self, members: &[(&str, &[u8])]) -> Vec<u8> {
            // ZipWriter needs Seek: a cursor over the bytes, drained at
            // the end.
            let mut cursor = io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut cursor);
                let options = zip::write::SimpleFileOptions::default();
                for (name, contents) in members {
                    self.write(name, contents);
                    writer
                        .start_file((*name).to_owned(), options)
                        .expect("start");
                    writer.write_all(contents).expect("write");
                }
                writer.finish().expect("finish");
            }
            cursor.into_inner()
        }
    }

    /// A single-file gzip archive.
    fn gz(contents: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(contents).expect("write");
        encoder.finish().expect("finish")
    }

    #[test]
    fn the_single_member_pick_finds_the_binary_in_every_container() {
        let fixtures = Fixtures::new();
        let entry = bin_entry("tool", &[("linux-x86_64", "https://x/tool")]);

        // tar.gz: the binary beside noise.
        let archive = fixtures.tar_gz(&[("tool", b"from-tar"), ("readme.md", b"docs")]);
        assert_eq!(
            extract_member(&archive, Archive::TarGz, &entry).expect("member"),
            b"from-tar"
        );

        // zip: same story.
        let archive = fixtures.zip(&[("tool", b"from-zip"), ("readme.md", b"docs")]);
        assert_eq!(
            extract_member(&archive, Archive::Zip, &entry).expect("member"),
            b"from-zip"
        );

        // A bare .gz is the binary itself.
        assert_eq!(
            extract_member(&gz(b"raw-bytes"), Archive::Gz, &entry).expect("member"),
            b"raw-bytes"
        );
        // Raw bytes pass through.
        assert_eq!(
            extract_member(b"as-is", Archive::Raw, &entry).expect("member"),
            b"as-is"
        );

        // No matching member: an error, not a wrong file.
        let archive = fixtures.tar_gz(&[("other", b"x")]);
        assert!(matches!(
            extract_member(&archive, Archive::TarGz, &entry),
            Err(InstallError::NoMember { .. })
        ));
    }

    #[test]
    fn the_windows_exe_suffix_and_path_override_are_honoured() {
        let fixtures = Fixtures::new();
        let mut entry = bin_entry("tool", &[("linux-x86_64", "https://x/tool")]);
        // `tool.exe` in the archive matches `tool`.
        let archive = fixtures.tar_gz(&[("tool.exe", b"exe")]);
        assert_eq!(
            extract_member(&archive, Archive::TarGz, &entry).expect("member"),
            b"exe"
        );

        // The `path` field overrides the name match — exact member.
        entry.path = Some("bin/tool".to_owned());
        let archive = fixtures.tar_gz(&[("tool", b"root"), ("bin/tool", b"nested")]);
        assert_eq!(
            extract_member(&archive, Archive::TarGz, &entry).expect("member"),
            b"nested"
        );
    }

    #[test]
    fn the_tree_extraction_stays_inside_its_root() {
        let fixtures = Fixtures::new();
        let dest = fixtures.dir.path().join("tree");
        // A well-formed tar extracts under `dest`, nested members and all.
        let raw = fixtures.tar_gz(&[("ok/file.txt", b"fine"), ("top.txt", b"top")]);
        extract_tree(&raw, Archive::TarGz, &dest).expect("tree extracts");
        assert!(
            dest.join("ok/file.txt").is_file(),
            "the nested member lands"
        );
        assert!(dest.join("top.txt").is_file());

        // The sanitizer — the wall between a network archive and the
        // app's own cache — refuses everything that does not normalize
        // inside `dest`. (The tar crate itself refuses to even *write*
        // a `..` member, so the hostile archive is asserted at this
        // level.)
        assert!(sanitize_member(&dest, Path::new("../escaped.txt")).is_none());
        assert!(sanitize_member(&dest, Path::new("/etc/passwd")).is_none());
        assert!(sanitize_member(&dest, Path::new("./a/../b.txt")).is_none());
        assert_eq!(
            sanitize_member(&dest, Path::new("ok/file.txt")),
            Some(dest.join("ok/file.txt"))
        );
    }

    /// Tree servers execute binaries beside their launcher — the
    /// kotlin-server tree runs helpers of its bundled JBR — so the
    /// exec bits the archive declares have to survive extraction; the
    /// flat mode `fs::write` defaults to would leave them unrunnable.
    #[test]
    #[cfg(unix)]
    fn the_tree_extraction_preserves_member_modes() {
        use std::os::unix::fs::PermissionsExt as _;
        let fixtures = Fixtures::new();
        let dest = fixtures.dir.path().join("tree");
        let raw = fixtures
            .tar_gz_with_modes(&[("payload.txt", b"docs", 0o644), ("bin/tool", b"#!", 0o755)]);
        extract_tree(&raw, Archive::TarGz, &dest).expect("tree extracts");
        let mode_of = |rel: &str| {
            fs::metadata(dest.join(rel))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode_of("payload.txt"), 0o644);
        assert_eq!(mode_of("bin/tool"), 0o755);
    }

    #[test]
    fn the_installed_marker_round_trips_and_detects_drift() {
        let root = tempfile::tempdir().expect("tempdir");
        let root = root.path();
        let mut installed = Installed::default();
        installed.record("tool", "1.0");
        installed.save(root).expect("saves");

        let loaded = Installed::load(root);
        assert_eq!(loaded.version_of("tool"), Some("1.0"));

        // A corrupt marker reads as nothing installed — one redundant
        // download at worst.
        fs::write(marker_path(root), b"{ not json").expect("corrupt");
        assert!(Installed::load(root).version_of("tool").is_none());
    }

    #[test]
    fn managed_current_needs_version_and_files_to_agree() {
        let root = tempfile::tempdir().expect("tempdir");
        let root = root.path();
        let entry = Entry::Bin(bin_entry("tool", &[("linux-x86_64", "https://x/tool")]));
        let mut installed = Installed::default();

        // Nothing recorded: not current.
        assert!(!managed_current(&entry, root, &installed));

        // Recorded but no file on disk (the cache was swept): stale.
        installed.record("tool", "1");
        assert!(!managed_current(&entry, root, &installed));

        // The file appears: current.
        let binary = installed_binary(root, "tool");
        fs::create_dir_all(binary.parent().expect("parent")).expect("dirs");
        fs::write(&binary, b"x").expect("write");
        assert!(managed_current(&entry, root, &installed));

        // The pin moves with the registry: stale again.
        let Entry::Bin(bumped) = &entry else {
            unreachable!("the fixture is a binary entry")
        };
        let mut bumped = bumped.clone();
        bumped.version = "2".to_owned();
        assert!(!managed_current(&Entry::Bin(bumped), root, &installed));
    }

    #[test]
    fn the_extension_scan_reads_changed_file_names() {
        let names = [
            "src/main.rs".to_owned(),
            "web/app.tsx".to_owned(),
            "notes.md".to_owned(),
            ".gitignore".to_owned(),
        ];
        let extensions: BTreeSet<String> = names
            .iter()
            .filter_map(|name| extension_of(name).map(str::to_owned))
            .collect();
        assert!(extensions.contains("rs"), "{extensions:?}");
        assert!(extensions.contains("tsx"), "{extensions:?}");
        // Deleted files count too — the scan is by name, not by side.
        assert!(extensions.contains("md"), "{extensions:?}");
        // Dotfiles carry no extension.
        assert!(!extensions.contains("gitignore"), "{extensions:?}");
    }

    #[test]
    fn the_path_probe_finds_what_the_directory_holds() {
        let fixtures = Fixtures::new();
        let dir = fixtures.dir.path();
        fixtures.write("prog", b"#!");
        let path = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
            .chain([dir.to_path_buf()])
            .collect::<Vec<_>>();
        let joined = std::env::join_paths(path).expect("join");
        assert!(find_on_path_in("prog", &joined).is_some());
        assert!(find_on_path_in("absent-program", &joined).is_none());
    }

    #[test]
    fn the_rewrite_points_the_entry_at_the_managed_copy() {
        let mut entry = LSPConfig {
            cmd: vec!["tool".to_owned(), "--stdio".to_owned()],
            file_extensions: vec!["tl".to_owned()],
            root_markers: vec![".git".to_owned()],
            language_ids: std::collections::HashMap::new(),
        };

        // A binary: only `cmd[0]` moves, the args ride along.
        rewrite(
            &mut entry,
            Placement::Binary(PathBuf::from("/cache/lsp/bin/tool")),
        );
        assert_eq!(
            entry.cmd,
            vec!["/cache/lsp/bin/tool".to_owned(), "--stdio".to_owned()]
        );

        // npm: the command becomes `node <entry>` — the package's own
        // args after the binary name are kept.
        rewrite(
            &mut entry,
            Placement::Npm {
                node: PathBuf::from("/usr/bin/node"),
                js: PathBuf::from("/cache/lsp/npm/node_modules/pkg/bin/cli.js"),
            },
        );
        assert_eq!(
            entry.cmd,
            vec![
                "/usr/bin/node".to_owned(),
                "/cache/lsp/npm/node_modules/pkg/bin/cli.js".to_owned(),
                "--stdio".to_owned(),
            ]
        );
    }

    #[test]
    fn the_npm_manifest_resolves_either_bin_shape() {
        let many: NpmManifest =
            serde_json::from_str(r#"{"bin": {"one": "a.js", "two": "b.js"}}"#).expect("map");
        assert_eq!(
            many.bin.as_ref().expect("bin").entry_for("two"),
            Some("b.js")
        );
        assert_eq!(many.bin.as_ref().expect("bin").entry_for("three"), None);

        let one: NpmManifest = serde_json::from_str(r#"{"bin": "solo.js"}"#).expect("string");
        assert_eq!(
            one.bin.as_ref().expect("bin").entry_for("anything"),
            Some("solo.js")
        );
    }
}
