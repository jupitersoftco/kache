//! Deferred macOS debug bundles (`[cache] macos_debug_bundle = "deferred"`).
//!
//! A cached macOS executable with unpacked debug info is stored with a
//! `.dSYM` that `dsymutil` builds from the objects its `N_OSO` debug map
//! names (kunobi-ninja/kache#319). For a large test harness that is seconds
//! of work after the link, all of it on the build's critical path. This
//! module moves it to the daemon without changing what gets stored:
//!
//! - The wrapper clones (`clonefile`) the executable, every object or archive
//!   its debug map names under the link's `-oso_prefix` root, and the entry's
//!   other files into a staging directory under the store's handoff
//!   directory. The clones share blocks with the originals, so they are cheap,
//!   and they keep the link-time bytes when the next build rewrites the
//!   originals in place. A clone that cannot be made (another volume, a
//!   missing object) declines the deferral.
//! - A deferral that is declined for any reason (a full queue, no daemon, a
//!   clone that failed) does not run `dsymutil` on the build's critical path:
//!   the wrapper leaves rustc's outputs as they are and stores nothing for
//!   this compile. Only `sync` runs `dsymutil` in the wrapper.
//! - The wrapper sends [`PublishRustcDebugRequest`]. The daemon accepts by
//!   renaming the staging directory into a job directory; a wrapper whose
//!   wait ran out withdraws by renaming it first. Exactly one rename wins, so
//!   exactly one side owns the work.
//! - A daemon worker runs `dsymutil` at utility priority from the job's
//!   `objects/` directory, the same relative layout the synchronous path
//!   reads from Cargo's profile directory. It points the bundle's recorded
//!   executable path back at the build's executable, places a copy of the
//!   bundle next to that executable if it is still the one that was linked
//!   (same `LC_UUID`), stages the bundle file by file with a manifest as
//!   `sync` does (kunobi-ninja/kache#1905), and stores executable, other
//!   files and bundle in one put. Restores see the same entry either way.
//! - Until that put the key has no entry: a build that needs it meanwhile
//!   misses and compiles. A bundle that fails, or runs past a time limit that
//!   grows with the job's inputs, stores nothing: no executable is stored
//!   without its bundle. The daemon writes the compile's event once the job
//!   ends, with the reason in its store error when nothing was stored, so
//!   `kache stats` and `kache explain` show it. Jobs are not persisted. A
//!   daemon that stops refuses new jobs, drops queued ones and gives running
//!   ones [`DRAIN_BUDGET`] to finish; then it kills their `dsymutil` (with
//!   its process group) and drops them too. Each dropped job writes its
//!   event. The next daemon removes the job directories one that crashed
//!   left before it accepts work.

use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};

use crate::compiler::macho_debug_map::{oso_file, read_debug_map_at, uuid_hex};
use crate::config::Config;
use crate::daemon::{Daemon, Request, Response};
use crate::daemon_publish::{HandoffFile, handoff_dir};
use crate::store::{KeyLock, Store};

pub(crate) use kache_protocol::PublishRustcDebugRequest;

/// Every directory this module creates under the handoff directory starts
/// with this, so the orphan sweep reclaims what a crash leaves.
pub(crate) const DIR_PREFIX: &str = "dsym-";
/// A wrapper's staging directory, until the daemon renames it.
const STAGE_PREFIX: &str = "dsym-stage-";
/// A daemon job directory. Only a running daemon owns one.
const JOB_PREFIX: &str = "dsym-job-";
/// Suffix a wrapper renames its staging directory to when it withdraws.
const WITHDRAWN_SUFFIX: &str = ".withdrawn";

/// Executable clone inside a staging directory.
const EXECUTABLE_DIR: &str = "bin";
/// Mirror of the `-oso_prefix` root: `dsymutil` runs from here.
const OBJECTS_DIR: &str = "objects";
/// The entry's other files.
const FILES_DIR: &str = "files";
/// `dsymutil` output inside a job directory.
const OUTPUT_DIR: &str = "out";
/// The bundle staged for the store, a manifest and one file per regular file.
const BUNDLE_FILES_DIR: &str = "bundle";

/// Jobs at once. Each runs `dsymutil` with [`DSYMUTIL_THREADS`].
pub(crate) const WORKERS: usize = 2;
/// Accepted jobs waiting for a worker. A full queue declines, and that
/// wrapper does not store its executable.
pub(crate) const QUEUE_CAPACITY: usize = 8;
const DSYMUTIL_THREADS: &str = "2";
/// How long a wrapper waits for the daemon to accept. Acceptance is a rename;
/// the alternative is seconds of `dsymutil`.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a finished job waits for a peer that holds the key.
const PEER_WAIT: Duration = Duration::from_secs(30);
/// How long one `dsymutil` may run at least before it is killed, so a hung
/// run cannot hold a worker forever. Nothing is stored then. See
/// [`dsymutil_timeout`].
const DSYMUTIL_TIMEOUT_FLOOR: Duration = Duration::from_secs(600);
/// What [`dsymutil_timeout`] adds per MiB of the job's inputs. A 276 MB
/// executable with 4.1 GiB of objects took 217 s at utility priority with
/// two threads, about 50 ms per MiB; this allows five times that.
const DSYMUTIL_TIMEOUT_PER_MIB: Duration = Duration::from_millis(250);
/// How long a stopping daemon lets running jobs finish before it kills their
/// `dsymutil`. The publish worker's stall window: both drains run at once.
pub(crate) const DRAIN_BUDGET: Duration = crate::daemon_publish::PUBLISH_DRAIN_STALL;
/// After [`DRAIN_BUDGET`], how long the workers get to kill and reap their
/// `dsymutil` and write the events of the jobs left. Each checks every
/// [`POLL`].
pub(crate) const ABORT_GRACE: Duration = Duration::from_secs(2);
/// How often a worker checks its `dsymutil`.
const POLL: Duration = Duration::from_millis(20);
/// Age after which a sibling `.<name>.dSYM.kache-*` directory is taken to be
/// one a stopped daemon left behind mid-install.
const INSTALL_LEFTOVER_AGE: Duration = Duration::from_secs(3600);

/// Whether this compile's bundle is one to defer: the configuration asks for
/// it, the host is macOS, and the executable's objects are still on disk
/// (`split-debuginfo=unpacked`). Packed debug info already has its `.dSYM`,
/// which the synchronous path only tars.
pub(crate) fn wanted(
    mode: crate::config::MacosDebugBundle,
    host_os: &str,
    split_debuginfo: Option<&str>,
) -> bool {
    mode == crate::config::MacosDebugBundle::Deferred
        && host_os == "macos"
        && split_debuginfo == Some("unpacked")
}

// ── Wrapper side ─────────────────────────────────────────────────

/// What the entry records besides its files.
pub(crate) struct EntryFields<'a> {
    pub(crate) cache_key: &'a str,
    /// The key whose lock the wrapper holds (see [`PublishRustcDebugRequest::lock_key`]).
    pub(crate) lock_key: &'a str,
    pub(crate) crate_name: &'a str,
    pub(crate) crate_types: &'a [String],
    pub(crate) features: &'a [String],
    pub(crate) target: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) rustc_identity: Option<&'a str>,
    pub(crate) unit: Option<&'a str>,
    pub(crate) package: Option<&'a str>,
    pub(crate) stdout: &'a str,
    pub(crate) stderr: &'a str,
    pub(crate) compile_time_ms: u64,
    pub(crate) publishes_to_remote: bool,
    /// The compile's event, for the daemon to write when the job ends.
    pub(crate) event: Option<&'a crate::events::BuildEvent>,
}

/// The executable a deferred bundle is built from.
pub(crate) struct LinkedExecutable<'a> {
    /// Absolute path the build left it at.
    pub(crate) path: &'a Path,
    /// Its name in the entry.
    pub(crate) store_name: &'a str,
    /// The `-oso_prefix` root its relative `N_OSO` paths resolve against.
    pub(crate) oso_root: &'a Path,
    /// The sysroot of the rustc that linked it. Its rlibs are the only
    /// absolute `N_OSO` paths a job may read where they are.
    pub(crate) sysroot: Option<&'a Path>,
    /// The `dsymutil` to run.
    pub(crate) dsymutil: &'a Dsymutil,
}

/// The `dsymutil` the synchronous path would run: the program as the build's
/// environment names it, and that whole environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dsymutil {
    pub(crate) program: String,
    pub(crate) env: Vec<(String, String)>,
}

impl Dsymutil {
    /// What `command` runs: its program and every variable it sets. The
    /// synchronous path's command clears the environment first, so these are
    /// all it sees. A program or variable that is not UTF-8 cannot travel in
    /// a request, and the caller keeps the synchronous path.
    pub(crate) fn from_command(command: &Command) -> Option<Self> {
        let program = command.get_program().to_str()?.to_owned();
        let mut env = Vec::new();
        for (name, value) in command.get_envs() {
            let Some(value) = value else {
                continue;
            };
            env.push((name.to_str()?.to_owned(), value.to_str()?.to_owned()));
        }
        Some(Self { program, env })
    }
}

/// Outcome of offering a deferred bundle to the daemon.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Handoff {
    /// The daemon owns the job, the staging directory and the store.
    Accepted,
    /// The wrapper stores nothing for this compile; `reason` says why.
    Declined(String),
}

/// Clone what the job needs and offer it to the daemon. `files` are the
/// entry's files as the store would read them, `(path, store name)`; the
/// executable among them is replaced by its clone.
pub(crate) fn hand_off(
    config: &Config,
    entry: &EntryFields<'_>,
    files: &[(PathBuf, String)],
    executable: &LinkedExecutable<'_>,
) -> Handoff {
    let _trace = crate::phase_trace::phase("debug_bundle_handoff");
    let socket = config.socket_path();
    #[cfg(unix)]
    if !socket.exists() {
        return Handoff::Declined("no daemon socket".to_string());
    }
    let capture = match capture(&handoff_dir(config), files, executable, &clone_file) {
        Ok(capture) => capture,
        Err(error) => return Handoff::Declined(format!("capture failed: {error:#}")),
    };
    let request = request_for(entry, executable, &capture);
    let reply = crate::daemon::send_request_with_timeout(
        &socket,
        &Request::PublishRustcDebug(Box::new(request)),
        HANDOFF_TIMEOUT,
    );
    finish_handoff(capture.dir, reply)
}

/// A filled staging directory.
#[derive(Debug)]
struct Capture {
    dir: PathBuf,
    /// The executable clone, relative to `dir`.
    executable: String,
    /// Every entry file, relative to `dir`, in the order given.
    files: Vec<HandoffFile>,
    uuid: [u8; 16],
}

/// Removes a staging directory unless disarmed.
struct StagingGuard(Option<PathBuf>);

impl StagingGuard {
    fn disarm(mut self) -> PathBuf {
        self.0.take().expect("armed guard")
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Fill a new staging directory under `parent` with link-time clones.
/// `clone` makes each copy of the executable and its objects: copy-on-write
/// in production ([`clone_file`]).
fn capture(
    parent: &Path,
    files: &[(PathBuf, String)],
    executable: &LinkedExecutable<'_>,
    clone: &dyn Fn(&Path, &Path) -> Result<()>,
) -> Result<Capture> {
    let _trace = crate::phase_trace::phase("debug_bundle_capture");
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let guard = StagingGuard(Some(
        tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempdir_in(parent)?
            .keep(),
    ));
    let dir = guard.0.clone().expect("armed guard");

    let file_name = executable
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .context("the executable has no usable file name")?;
    let executable_rel = format!("{EXECUTABLE_DIR}/{file_name}");
    let executable_clone = dir.join(&executable_rel);
    std::fs::create_dir(dir.join(EXECUTABLE_DIR))?;
    clone(executable.path, &executable_clone)?;

    // Read the clone, not the original: its debug map is the one `dsymutil`
    // will read, whatever happens to the original meanwhile.
    let Some(map) = read_debug_map_at(&executable_clone)? else {
        bail!("not a thin 64-bit Mach-O executable with a UUID");
    };
    let objects = dir.join(OBJECTS_DIR);
    std::fs::create_dir(&objects)?;
    for entry in &map.objects {
        let Some(relative) = object_to_capture(oso_file(entry), executable.sysroot)? else {
            continue;
        };
        let target = objects.join(relative);
        if target.exists() {
            continue; // another member of an archive already cloned
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        clone(&executable.oso_root.join(relative), &target)?;
    }

    std::fs::create_dir(dir.join(FILES_DIR))?;
    let mut staged = Vec::with_capacity(files.len());
    for (index, (path, store_name)) in files.iter().enumerate() {
        if path == executable.path {
            staged.push(HandoffFile {
                path: executable_rel.clone(),
                store_name: store_name.clone(),
            });
            continue;
        }
        let relative = format!("{FILES_DIR}/{index}-{}", flat_name(store_name));
        copy_file(path, &dir.join(&relative))?;
        staged.push(HandoffFile {
            path: relative,
            store_name: store_name.clone(),
        });
    }
    ensure!(
        staged.iter().any(|file| file.path == executable_rel),
        "the executable is not among the entry's files"
    );
    Ok(Capture {
        dir: guard.disarm(),
        executable: executable_rel,
        files: staged,
        uuid: map.uuid,
    })
}

/// The path to clone for one `N_OSO` file, relative to the `-oso_prefix`
/// root, or `None` for an rlib of the toolchain's sysroot, which no build
/// rewrites; `dsymutil` reads those where they are. Any other absolute path
/// (a static archive a build script wrote and may rewrite, or an object the
/// prefix did not strip) and a relative path that leaves the root decline
/// the deferral.
fn object_to_capture<'a>(file: &'a str, sysroot: Option<&Path>) -> Result<Option<&'a Path>> {
    let path = Path::new(file);
    if path.is_absolute() {
        ensure!(
            sysroot.is_some_and(|sysroot| in_sysroot(path, sysroot)),
            "{file} is outside the -oso_prefix root and the toolchain sysroot"
        );
        return Ok(None);
    }
    ensure!(is_plain_relative(path), "unexpected OSO path {file}");
    Ok(Some(path))
}

/// Under `sysroot` as spelled, or as it resolves through links.
fn in_sysroot(path: &Path, sysroot: &Path) -> bool {
    path.starts_with(sysroot)
        || std::fs::canonicalize(sysroot).is_ok_and(|real| path.starts_with(real))
}

/// Non-empty, and only normal components: no root, `.` or `..`.
fn is_plain_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// A store name as one path component.
fn flat_name(store_name: &str) -> String {
    store_name
        .chars()
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect()
}

/// Copy-on-write clone; nothing else. A deferral that would copy gigabytes of
/// objects is slower than the `dsymutil` it moves off the build.
fn clone_file(source: &Path, target: &Path) -> Result<()> {
    kache_fs::try_reflink(source, target).with_context(|| {
        format!(
            "cloning {} (copy-on-write is required to defer)",
            source.display()
        )
    })
}

/// Clone, or copy where the volume cannot clone. For the entry's small
/// files, which may sit in a private temporary directory on another volume.
fn copy_file(source: &Path, target: &Path) -> Result<()> {
    if kache_fs::try_reflink(source, target).is_ok() {
        return Ok(());
    }
    std::fs::copy(source, target)
        .with_context(|| format!("copying {}", source.display()))
        .map(|_| ())
}

fn request_for(
    entry: &EntryFields<'_>,
    executable: &LinkedExecutable<'_>,
    capture: &Capture,
) -> PublishRustcDebugRequest {
    PublishRustcDebugRequest {
        client_version: Some(crate::VERSION.to_owned()),
        cache_key: entry.cache_key.to_owned(),
        lock_key: entry.lock_key.to_owned(),
        crate_name: entry.crate_name.to_owned(),
        crate_types: entry.crate_types.to_vec(),
        features: entry.features.to_vec(),
        target: entry.target.to_owned(),
        profile: entry.profile.to_owned(),
        rustc_identity: entry.rustc_identity.map(str::to_owned),
        unit: entry.unit.map(str::to_owned),
        package: entry.package.map(str::to_owned),
        stdout: entry.stdout.to_owned(),
        stderr: entry.stderr.to_owned(),
        compile_time_ms: entry.compile_time_ms,
        publishes_to_remote: entry.publishes_to_remote,
        staging_dir: capture.dir.to_string_lossy().into_owned(),
        files: capture.files.clone(),
        executable: capture.executable.clone(),
        bundle_stem: executable.store_name.to_owned(),
        installed_executable: executable.path.to_string_lossy().into_owned(),
        uuid: uuid_hex(&capture.uuid),
        dsymutil: executable.dsymutil.program.clone(),
        dsymutil_env: executable.dsymutil.env.clone(),
        event: entry.event.cloned(),
    }
}

/// Settle ownership of `dir` after the daemon's reply. An `ok` reply means
/// the daemon renamed it. Anything else, a timeout included, is resolved by
/// renaming it ourselves: if that finds it gone, the daemon took it.
fn finish_handoff(dir: PathBuf, reply: Result<String>) -> Handoff {
    let reason = match reply {
        Ok(line) => match serde_json::from_str::<Response>(&line) {
            Ok(response) if response.ok => return Handoff::Accepted,
            Ok(response) => response
                .error
                .unwrap_or_else(|| "daemon declined without a reason".to_string()),
            Err(error) => format!("unreadable daemon reply: {error}"),
        },
        Err(error) => format!("{error:#}"),
    };
    let mut withdrawn = dir.clone().into_os_string();
    withdrawn.push(WITHDRAWN_SUFFIX);
    match std::fs::rename(&dir, &withdrawn) {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&withdrawn);
            Handoff::Declined(reason)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Handoff::Accepted,
        // Still in place, and the daemon may yet take it. Store here too: a
        // second put of the same key finds the first and stops.
        Err(error) => Handoff::Declined(format!("{reason}; withdrawing failed: {error}")),
    }
}

// ── Daemon side ──────────────────────────────────────────────────

/// An accepted job: the request, its paths now under `dir`.
pub(crate) struct DebugBundleJob {
    request: PublishRustcDebugRequest,
    dir: PathBuf,
    uuid: [u8; 16],
}

/// The daemon's queue of accepted jobs, drained by [`WORKERS`] threads.
pub(crate) struct DebugBundleQueue {
    tx: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<DebugBundleJob>>>,
    closing: AtomicBool,
    aborting: AtomicBool,
}

impl DebugBundleQueue {
    pub(crate) fn new() -> Self {
        Self {
            tx: std::sync::Mutex::new(None),
            closing: AtomicBool::new(false),
            aborting: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_sender(&self, tx: tokio::sync::mpsc::Sender<DebugBundleJob>) {
        if let Ok(mut slot) = self.tx.lock() {
            *slot = Some(tx);
        }
    }

    fn sender(&self) -> Option<tokio::sync::mpsc::Sender<DebugBundleJob>> {
        self.tx.lock().ok().and_then(|slot| slot.clone())
    }

    /// Refuse new jobs and drop queued ones, each with its event. A running
    /// job goes on and stores its entry if it finishes before [`Self::abort`].
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::Release);
        if let Ok(mut slot) = self.tx.lock() {
            slot.take();
        }
    }

    /// [`Self::close`], and stop running jobs too: a worker kills its
    /// `dsymutil` within [`POLL`] and drops the job. An unstored entry is
    /// only a later miss.
    pub(crate) fn abort(&self) {
        self.aborting.store(true, Ordering::Release);
        self.close();
    }

    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    fn is_aborting(&self) -> bool {
        self.aborting.load(Ordering::Acquire)
    }
}

fn refused(reason: &str) -> Response {
    Response::err(format!("debug bundle refused: {reason}"))
}

/// Why `request` cannot be a job, or the executable's UUID when it can.
fn validate(config: &Config, request: &PublishRustcDebugRequest) -> Result<[u8; 16], String> {
    if !crate::cache_key::is_valid_cache_key(&request.cache_key)
        || !crate::cache_key::is_valid_cache_key(&request.lock_key)
    {
        return Err("invalid cache key".to_string());
    }
    if request.dsymutil.is_empty() {
        return Err("no dsymutil".to_string());
    }
    let staging = Path::new(&request.staging_dir);
    let owned = staging.parent() == Some(handoff_dir(config).as_path())
        && staging
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(STAGE_PREFIX) && !name.contains(".."));
    if !owned {
        return Err(format!(
            "{} is not a staging directory of this store",
            request.staging_dir
        ));
    }
    if let Some(file) = request
        .files
        .iter()
        .find(|file| !is_plain_relative(Path::new(&file.path)))
    {
        return Err(format!("{} is not inside the staging directory", file.path));
    }
    if !request
        .files
        .iter()
        .any(|file| file.path == request.executable)
    {
        return Err("the executable is not among the files".to_string());
    }
    if request.bundle_stem.is_empty() || request.bundle_stem.contains(['/', '\\']) {
        return Err(format!("invalid bundle name {:?}", request.bundle_stem));
    }
    if !Path::new(&request.installed_executable).is_absolute() {
        return Err("the installed executable path is not absolute".to_string());
    }
    parse_uuid(&request.uuid).ok_or_else(|| format!("invalid uuid {:?}", request.uuid))
}

fn parse_uuid(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut uuid = [0_u8; 16];
    for (index, byte) in uuid.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(uuid)
}

impl Daemon {
    /// Take a wrapper's staging directory if the request is sound and the
    /// queue has room. The rename is the acceptance: from then on the
    /// wrapper's withdrawal finds nothing to rename and leaves the job here.
    pub(crate) fn handle_publish_rustc_debug(&self, request: PublishRustcDebugRequest) -> Response {
        let config = self.config();
        let uuid = match validate(config, &request) {
            Ok(uuid) => uuid,
            Err(reason) => return refused(&reason),
        };
        let Some(tx) = self.debug_bundle_queue().sender() else {
            return refused("queue closed");
        };
        let permit = match tx.try_reserve_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => return refused("queue full"),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return refused("queue closed");
            }
        };
        match take_staging(&handoff_dir(config), Path::new(&request.staging_dir)) {
            Ok(dir) => {
                permit.send(DebugBundleJob { request, dir, uuid });
                Response::ok()
            }
            Err(error) => refused(&format!("{error:#}")),
        }
    }
}

/// Rename `staging` to a new job directory under `parent`.
fn take_staging(parent: &Path, staging: &Path) -> Result<PathBuf> {
    // A unique empty directory; renaming a directory onto an empty one
    // replaces it.
    let job = tempfile::Builder::new()
        .prefix(JOB_PREFIX)
        .tempdir_in(parent)?
        .keep();
    if let Err(error) = std::fs::rename(staging, &job) {
        let _ = std::fs::remove_dir(&job);
        return Err(error).context("taking the staging directory");
    }
    Ok(job)
}

/// Remove every job directory. Called before a daemon accepts jobs: any job
/// directory then belongs to a daemon that stopped, and its job is gone.
pub(crate) fn remove_abandoned_jobs(config: &Config) -> usize {
    let Ok(entries) = std::fs::read_dir(handoff_dir(config)) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let is_job = entry.file_name().to_string_lossy().starts_with(JOB_PREFIX)
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_job && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The startup note for `removed` job directories a previous daemon left, or
/// `None` when it left none.
pub(crate) fn abandoned_jobs_note(removed: usize) -> Option<String> {
    (removed > 0).then(|| format!("removed {removed} debug bundle jobs a previous daemon left"))
}

/// Start the workers. Each has its own store connection and runs one job
/// at a time; they share the queue. The receiver resolves once every worker
/// has exited, after [`DebugBundleQueue::close`] and the queue's last job:
/// each worker holds the sender until it returns or panics, and the receiver
/// completes when the last one is dropped. [`drain_jobs`] bounds that wait.
pub(crate) fn spawn_workers(
    daemon: Arc<Daemon>,
    rx: tokio::sync::mpsc::Receiver<DebugBundleJob>,
) -> std::io::Result<tokio::sync::oneshot::Receiver<()>> {
    let runtime = tokio::runtime::Handle::current();
    let rx = Arc::new(std::sync::Mutex::new(rx));
    let (running, done) = tokio::sync::oneshot::channel::<()>();
    let running = Arc::new(running);
    for index in 0..WORKERS {
        let daemon = Arc::clone(&daemon);
        let rx = Arc::clone(&rx);
        let runtime = runtime.clone();
        let running = Arc::clone(&running);
        std::thread::Builder::new()
            .name(format!("kache-dsym-{index}"))
            .spawn(move || {
                let _running = running;
                // Uploads are queued through the runtime, as for cc publishes.
                let _runtime = runtime.enter();
                lower_thread_priority();
                run_worker(&daemon, &rx);
            })?;
    }
    Ok(done)
}

/// Wait for the workers to exit after [`DebugBundleQueue::close`]: `budget`
/// for running jobs to finish, then [`DebugBundleQueue::abort`] and `grace`
/// for the workers to kill their `dsymutil` and drop what is left. Whether
/// they exited; a worker that did not is in a put or a tar, and the jobs it
/// has not reached leave no event.
pub(crate) async fn drain_jobs(
    queue: &DebugBundleQueue,
    mut workers: tokio::sync::oneshot::Receiver<()>,
    budget: Duration,
    grace: Duration,
) -> bool {
    if tokio::time::timeout(budget, &mut workers).await.is_ok() {
        return true;
    }
    queue.abort();
    tokio::time::timeout(grace, workers).await.is_ok()
}

/// The shutdown warning when [`drain_jobs`] found workers still running.
pub(crate) fn drain_warning(exited: bool) -> Option<String> {
    (!exited).then(|| {
        format!(
            "debug bundle workers did not stop within {} s of shutdown; jobs they had not \
             reached leave no event",
            (DRAIN_BUDGET + ABORT_GRACE).as_secs()
        )
    })
}

fn run_worker(
    daemon: &Arc<Daemon>,
    rx: &std::sync::Mutex<tokio::sync::mpsc::Receiver<DebugBundleJob>>,
) {
    let config = daemon.config().clone();
    let store = Store::open(&config);
    while let Some(job) = rx.lock().ok().and_then(|mut rx| rx.blocking_recv()) {
        match &store {
            Ok(store) => {
                let timeout = dsymutil_timeout(job_input_bytes(&job.dir));
                process_job(daemon, &config, store, job, &dsymutil_command, timeout);
            }
            Err(error) => {
                let _cleanup = StagingGuard(Some(job.dir));
                let reason = format!("debug bundle worker has no store: {error:#}");
                tracing::warn!("{reason}");
                write_job_event(&config, job.request.event, &reason, Duration::ZERO);
            }
        }
    }
}

/// How long the `dsymutil` of a job with `input_bytes` of inputs may run:
/// [`DSYMUTIL_TIMEOUT_FLOOR`] plus [`DSYMUTIL_TIMEOUT_PER_MIB`] per MiB. A
/// fixed limit killed legitimate runs on 250 MB executables whose objects
/// add gigabytes; the limit is there for a hung run, not a slow one.
fn dsymutil_timeout(input_bytes: u64) -> Duration {
    let mib = u32::try_from(input_bytes >> 20).unwrap_or(u32::MAX);
    DSYMUTIL_TIMEOUT_FLOOR.saturating_add(DSYMUTIL_TIMEOUT_PER_MIB.saturating_mul(mib))
}

/// Bytes of the files `dsymutil` reads from the job directory: the
/// executable and the objects. Toolchain rlibs, read in place, are not
/// counted. Unreadable entries count as empty.
fn job_input_bytes(dir: &Path) -> u64 {
    tree_bytes(&dir.join(EXECUTABLE_DIR)).saturating_add(tree_bytes(&dir.join(OBJECTS_DIR)))
}

fn tree_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| tree_bytes(&entry.path()))
            .fold(0, u64::saturating_add)
    })
}

/// Builds the `dsymutil` command for a job: the request, then the staged
/// executable, the bundle to write and the directory to run in.
type DsymutilCommand = dyn Fn(&PublishRustcDebugRequest, &Path, &Path, &Path) -> Command;

/// How one job ended.
#[derive(Debug, PartialEq, Eq)]
enum JobOutcome {
    /// Executable and bundle are stored as one entry.
    Stored,
    /// A peer stored the key first.
    PeerStored,
    /// `dsymutil` failed or ran out of time; nothing is stored, so no
    /// executable is ever stored without its bundle.
    BundleFailed(String),
    /// The put failed; nothing is stored.
    Failed(String),
    /// The daemon is stopping: the job was queued, or its `dsymutil` was
    /// still running at the end of [`DRAIN_BUDGET`]. Nothing is stored.
    Dropped,
}

impl JobOutcome {
    /// Why nothing was stored, for the compile's event; empty when the key
    /// is stored.
    fn store_error(&self) -> String {
        match self {
            Self::Stored | Self::PeerStored => String::new(),
            Self::BundleFailed(error) => format!("deferred debug bundle failed: {error}"),
            Self::Failed(error) => error.clone(),
            Self::Dropped => "the daemon stopped before the deferred debug bundle was built".into(),
        }
    }
}

/// Run one job to its end and write the compile's event. Its directory is
/// gone afterwards, whatever the outcome.
fn process_job(
    daemon: &Arc<Daemon>,
    config: &Config,
    store: &Store,
    job: DebugBundleJob,
    dsymutil: &DsymutilCommand,
    timeout: Duration,
) -> JobOutcome {
    let _cleanup = StagingGuard(Some(job.dir.clone()));
    let started = std::time::Instant::now();
    let outcome = run_job(daemon, config, store, &job, dsymutil, timeout);
    write_job_event(
        config,
        job.request.event,
        &outcome.store_error(),
        started.elapsed(),
    );
    outcome
}

fn run_job(
    daemon: &Arc<Daemon>,
    config: &Config,
    store: &Store,
    job: &DebugBundleJob,
    dsymutil: &DsymutilCommand,
    timeout: Duration,
) -> JobOutcome {
    let crate_name = &job.request.crate_name;
    let started = std::time::Instant::now();
    let queue = daemon.debug_bundle_queue();
    if queue.is_closing() {
        return JobOutcome::Dropped;
    }
    let files = match entry_files(job, dsymutil, timeout, &queue.aborting) {
        Ok(files) => files,
        // Killed for the abort, or failed while the daemon stops.
        Err(_) if queue.is_aborting() => return JobOutcome::Dropped,
        Err(error) => {
            let error = crate::wrapper::store_error_for_event(&error);
            tracing::warn!(
                "deferred debug bundle for {crate_name} failed after {} ms; not caching it: \
                 {error}",
                started.elapsed().as_millis()
            );
            return JobOutcome::BundleFailed(error);
        }
    };
    if queue.is_aborting() {
        return JobOutcome::Dropped;
    }
    let put = publish(store, &job.request, &files);
    crate::wrapper::after_store(config, store, put.as_ref().err());
    match put {
        Ok(true) => {
            if job.request.publishes_to_remote && config.remote.is_some() {
                crate::daemon_publish::enqueue_entry_upload(
                    daemon,
                    config,
                    &job.request.cache_key,
                    crate_name,
                );
            }
            tracing::info!(
                "stored {crate_name} with its deferred debug bundle after {} ms",
                started.elapsed().as_millis()
            );
            JobOutcome::Stored
        }
        Ok(false) => {
            tracing::debug!("{crate_name}: a peer stored the key first");
            JobOutcome::PeerStored
        }
        Err(error) => {
            let error = crate::wrapper::store_error_for_event(&error);
            tracing::warn!(
                "could not store {crate_name} from its deferred debug bundle job: {error}"
            );
            JobOutcome::Failed(error)
        }
    }
}

/// Write the compile's event the wrapper handed over, if it did, with
/// `store_error` (empty when the key is stored) and the job's time.
fn write_job_event(
    config: &Config,
    event: Option<crate::events::BuildEvent>,
    store_error: &str,
    elapsed: Duration,
) {
    let Some(mut event) = event else {
        return;
    };
    event.store_error = store_error.to_owned();
    event.daemon_store_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    event.store_handed_off = true;
    crate::wrapper::write_event_waiting(config, &event);
}

/// The entry's files, `(absolute path, store name)`, the bundle's manifest
/// and files among them. An error when the bundle could not be built: the job then stores
/// nothing.
fn entry_files(
    job: &DebugBundleJob,
    dsymutil: &DsymutilCommand,
    timeout: Duration,
    abort: &AtomicBool,
) -> Result<Vec<(PathBuf, String)>> {
    let mut files: Vec<(PathBuf, String)> = job
        .request
        .files
        .iter()
        .map(|file| (job.dir.join(&file.path), file.store_name.clone()))
        .collect();
    files.extend(build_bundle(job, dsymutil, timeout, abort)?);
    Ok(files)
}

/// Run `dsymutil`, place the bundle next to the build's executable, and
/// stage it as the synchronous path does: a manifest and one file per
/// regular file of the bundle. Returns them as `(path, store name)`.
/// `abort` stops `dsymutil` (see [`run_bounded`]).
fn build_bundle(
    job: &DebugBundleJob,
    dsymutil: &DsymutilCommand,
    timeout: Duration,
    abort: &AtomicBool,
) -> Result<Vec<(PathBuf, String)>> {
    let request = &job.request;
    let executable = job.dir.join(&request.executable);
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .context("the executable has no file name")?
        .to_owned();
    let output = job.dir.join(OUTPUT_DIR);
    std::fs::create_dir_all(&output)?;
    let objects = job.dir.join(OBJECTS_DIR);
    std::fs::create_dir_all(&objects)?;
    let bundle = output.join(format!("{name}.dSYM"));
    run_bounded(
        dsymutil(request, &executable, &bundle, &objects),
        &job.dir.join("dsymutil.log"),
        timeout,
        abort,
    )?;
    let installed = Path::new(&request.installed_executable);
    point_relocations_at(&bundle, &executable, installed)?;
    match install_beside(&bundle, installed, &job.uuid) {
        Ok(true) => link_uplifted_bundle(installed, &job.uuid),
        Ok(false) => tracing::debug!(
            "{} was replaced after its link; its bundle is only stored",
            installed.display()
        ),
        Err(error) => tracing::debug!(
            "could not place the bundle next to {}: {error:#}",
            installed.display()
        ),
    }
    let staged = job.dir.join(BUNDLE_FILES_DIR);
    std::fs::create_dir_all(&staged)?;
    let artifacts = crate::compiler::debug_bundle::stage(&bundle, &request.bundle_stem, &staged)?
        .into_artifacts();
    Ok(artifacts
        .into_iter()
        .map(|artifact| (artifact.path, artifact.store_name))
        .collect())
}

/// Run `command` to completion within `timeout`, its stderr in `log`. A run
/// past the timeout, or still running when `abort` is set, is killed with
/// everything it started. An exit other than success is an error that
/// carries the end of `log`.
fn run_bounded(
    mut command: Command,
    log: &Path,
    timeout: Duration,
    abort: &AtomicBool,
) -> Result<()> {
    let stderr = std::fs::File::create(log).context("creating the dsymutil log")?;
    // Its own process group, so a kill reaches what it starts as well.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr)
        .spawn()
        .context("starting dsymutil")?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("waiting for dsymutil")? {
            break status;
        }
        if abort.load(Ordering::Acquire) {
            kill_and_reap(&mut child);
            bail!("dsymutil was killed: the daemon is stopping");
        }
        if std::time::Instant::now() >= deadline {
            kill_and_reap(&mut child);
            bail!(
                "dsymutil ran longer than {} s and was killed",
                timeout.as_secs()
            );
        }
        std::thread::sleep(POLL);
    };
    let output = std::fs::read_to_string(log).unwrap_or_default();
    let output = output.trim();
    if !status.success() {
        let tail = &output[output.len().saturating_sub(4096)..];
        bail!("dsymutil exited with {status}: {tail}");
    }
    tracing::debug!("dsymutil: {output}");
    Ok(())
}

/// Kill `child`'s process group, which it leads (see [`run_bounded`]), then
/// reap it. The group outlives an exited leader until it is reaped, so the
/// signal cannot reach a group that reused the ID.
fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            // SAFETY: kill takes plain integers; a negative PID names the group.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The command the synchronous path runs (`dsymutil <executable> -o
/// <bundle>`, the build's program and environment), from `objects`, the
/// mirror of the `-oso_prefix` root. Adds `-j 2` and clamps it to utility
/// priority where macOS offers `taskpolicy`. Background priority throttled
/// a 276 MB executable's run from 217 s at utility to 673 s while builds
/// kept the machine busy, past the old fixed ten-minute limit.
fn dsymutil_command(
    request: &PublishRustcDebugRequest,
    executable: &Path,
    bundle: &Path,
    objects: &Path,
) -> Command {
    const TASKPOLICY: &str = "/usr/sbin/taskpolicy";
    let mut command = if Path::new(TASKPOLICY).exists() {
        let mut command = Command::new(TASKPOLICY);
        command.args(["-c", "utility"]).arg(&request.dsymutil);
        command
    } else {
        Command::new(&request.dsymutil)
    };
    command
        .env_clear()
        .envs(
            request
                .dsymutil_env
                .iter()
                .map(|(name, value)| (name, value)),
        )
        .args(["-j", DSYMUTIL_THREADS])
        .arg(executable)
        .arg("-o")
        .arg(bundle)
        .current_dir(objects);
    command
}

/// `dsymutil` records the path it read the executable from in each
/// `Contents/Resources/Relocations/<arch>/<name>.yml`. Name the executable
/// where the build left it, as the synchronous path does, so both produce
/// the same bundle bytes.
fn point_relocations_at(bundle: &Path, read_from: &Path, installed: &Path) -> Result<()> {
    let Ok(arches) = std::fs::read_dir(bundle.join("Contents/Resources/Relocations")) else {
        return Ok(());
    };
    let (from, to) = (read_from.to_string_lossy(), installed.to_string_lossy());
    for arch in arches {
        for file in std::fs::read_dir(arch?.path())? {
            let path = file?.path();
            if path.extension().is_none_or(|ext| ext != "yml") {
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            if let Some(rewritten) = rewrite_binary_path(&text, &from, &to) {
                std::fs::write(&path, rewritten)
                    .with_context(|| format!("writing {}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// `text` with its `binary-path:` value `from` replaced by `to`, or `None`
/// when no such line is there. The value is matched in each spelling LLVM's
/// YAML writer can give it, and `to` is written the way that writer would.
fn rewrite_binary_path(text: &str, from: &str, to: &str) -> Option<String> {
    let spellings = [yaml_single_quoted(from), yaml_double_quoted(from)];
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let ending = &line[body.len()..];
        if let Some(value) = body.strip_prefix("binary-path:") {
            let padding = &value[..value.len() - value.trim_start().len()];
            let value = value.trim();
            if value == from || spellings.iter().any(|spelling| spelling == value) {
                out.push_str("binary-path:");
                out.push_str(padding);
                out.push_str(&yaml_scalar(to));
                out.push_str(ending);
                changed = true;
                continue;
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

/// `value` as LLVM's YAML writer quotes a path (`yaml::needsQuotes`): any
/// byte outside ASCII, `DEL` or a control character other than tab, line feed
/// and carriage return needs double quotes; otherwise single quotes, which a
/// path's `/` always needs.
fn yaml_scalar(value: &str) -> String {
    let double = value
        .bytes()
        .any(|byte| byte >= 0x7f || (byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r')));
    if double {
        yaml_double_quoted(value)
    } else {
        yaml_single_quoted(value)
    }
}

fn yaml_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// LLVM's `yaml::escape` without escaping printable characters.
fn yaml_double_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\0' => out.push_str("\\0"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\x1b' => out.push_str("\\e"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02X}", c as u32)),
            '\u{85}' => out.push_str("\\N"),
            '\u{a0}' => out.push_str("\\_"),
            '\u{2028}' => out.push_str("\\L"),
            '\u{2029}' => out.push_str("\\P"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Put a copy of `bundle` at `<installed>.dSYM` if `installed` still has
/// `uuid`, replacing whatever bundle is there in one rename. `Ok(false)`
/// when the executable is gone or was relinked, checked before the copy and
/// again just before the rename: its own job, or a restore, supplies its
/// bundle. A bundle that lands after a relink anyway is harmless, because
/// lldb ignores a `.dSYM` whose UUID does not match.
fn install_beside(bundle: &Path, installed: &Path, uuid: &[u8; 16]) -> Result<bool> {
    if !has_uuid(installed, uuid) {
        return Ok(false);
    }
    let name = installed
        .file_name()
        .and_then(|name| name.to_str())
        .context("the executable has no file name")?;
    let parent = installed
        .parent()
        .context("the executable has no parent directory")?;
    let prefix = format!(".{name}.dSYM.kache-");
    remove_install_leftovers(parent, &prefix, INSTALL_LEFTOVER_AGE);
    let staged = StagingGuard(Some(
        tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(parent)?
            .keep(),
    ));
    let staged_path = staged.0.clone().expect("armed guard");
    // tempfile creates 0700; a `.dSYM` is read by whoever debugs the build.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o755))?;
    }
    copy_tree(bundle, &staged_path)?;
    if !has_uuid(installed, uuid) {
        return Ok(false);
    }
    exchange_into_place(
        &staged_path,
        &installed.with_file_name(format!("{name}.dSYM")),
    )?;
    // `staged_path` now holds the replaced bundle, if there was one; the
    // guard removes it.
    drop(staged);
    Ok(true)
}

/// Give Cargo's uplifted copy of `installed` the `.dSYM` link Cargo gives it
/// when the bundle exists in time. Best effort: a failure is only logged.
///
/// Cargo's `link_targets` walks a unit's outputs in `file_types` order, the
/// executable before its `.dSYM`. It copies the executable up (`fs::copy`
/// on macOS, so the copy keeps the `LC_UUID`), then skips the `.dSYM` if it
/// does not exist yet, and symlinks it if it does (`paths::link_or_copy`,
/// relative to the link's directory). A deferred bundle lands after rustc
/// returned. Either Cargo found it and made the link, or the copy is
/// already in place when this runs and the link is made here, as Cargo
/// would have made it.
fn link_uplifted_bundle(installed: &Path, uuid: &[u8; 16]) {
    match uplift_bundle_link(installed, uuid) {
        Ok(Some(link)) => tracing::debug!("linked {}", link.display()),
        Ok(None) => {}
        Err(error) => tracing::debug!(
            "could not link the uplifted bundle of {}: {error:#}",
            installed.display()
        ),
    }
}

/// Create `<uplifted>.dSYM` for the uplifted copy of `installed`, if there
/// is one with `uuid` and it has no `.dSYM` yet. Returns the link created.
///
/// A `deps/<name>-<hash>` executable is uplifted to the profile directory,
/// and the link is `deps/<name>-<hash>.dSYM`. An example stays in
/// `examples/`, and the link is `<name>-<hash>.dSYM`.
fn uplift_bundle_link(installed: &Path, uuid: &[u8; 16]) -> Result<Option<PathBuf>> {
    let file = installed
        .file_name()
        .and_then(|name| name.to_str())
        .context("the executable has no file name")?;
    let dir = installed
        .parent()
        .context("the executable has no parent directory")?;
    let bundle = format!("{file}.dSYM");
    let mut names = uplifted_names(file);
    let (uplift_dir, target) = if let Some(unit) = crate::cargo_layout::per_unit_out_dir(dir) {
        // Cargo 1.100 can put the metadata hash on the directory alone.
        names.extend(uplift_spellings(file));
        (unit.profile, dir.strip_prefix(unit.profile)?.join(&bundle))
    } else if dir.file_name().is_some_and(|name| name == "deps") {
        (
            dir.parent().context("deps has no parent directory")?,
            Path::new("deps").join(&bundle),
        )
    } else {
        (dir, PathBuf::from(&bundle))
    };
    for name in names {
        let uplifted = uplift_dir.join(&name);
        let is_file = std::fs::symlink_metadata(&uplifted).is_ok_and(|meta| meta.is_file());
        if !is_file || !has_uuid(&uplifted, uuid) {
            continue;
        }
        let link = uplift_dir.join(format!("{name}.dSYM"));
        if std::fs::symlink_metadata(&link).is_ok() {
            // Cargo's own link, or one already pointing at this bundle.
            return Ok(None);
        }
        symlink_dir(&target, &link).with_context(|| format!("linking {}", link.display()))?;
        return Ok(Some(link));
    }
    Ok(None)
}

/// The names Cargo may have uplifted `file` to: the name without the
/// `-<16 hex>` metadata hash, as the crate name spells it and with `_` as
/// `-` (a bin `my-bin` is `deps/my_bin-<hash>`). None without such a hash.
fn uplifted_names(file: &str) -> Vec<String> {
    let Some((stem, hash)) = file.rsplit_once('-') else {
        return Vec::new();
    };
    let is_hash = hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !is_hash || stem.is_empty() {
        return Vec::new();
    }
    uplift_spellings(stem)
}

fn uplift_spellings(stem: &str) -> Vec<String> {
    let hyphenated = stem.replace('_', "-");
    if hyphenated == stem {
        vec![stem.to_owned()]
    } else {
        vec![stem.to_owned(), hyphenated]
    }
}

#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Uplift links are a macOS concern; nothing links elsewhere.
#[cfg(not(unix))]
// The mutation lane runs on Linux and never compiles this body.
#[mutants::skip]
fn symlink_dir(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "directory links are not made off Unix",
    ))
}

fn has_uuid(executable: &Path, uuid: &[u8; 16]) -> bool {
    matches!(read_debug_map_at(executable), Ok(Some(map)) if map.uuid == *uuid)
}

/// Remove `prefix` directories in `dir` older than `age`: what an install
/// leaves when its daemon stops between the copy and the rename. Only this
/// executable's own prefix is matched, and a younger one may be another
/// job's install in progress.
fn remove_install_leftovers(dir: &Path, prefix: &str, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|elapsed| elapsed >= age)
            });
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(prefix))
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if ours && old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Copy the tree under `source` into the existing directory `target`.
fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let to = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            std::fs::create_dir(&to)?;
            copy_tree(&entry.path(), &to)?;
        } else {
            copy_file(&entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Move `staged` to `dest`. When `dest` already exists the two trade places,
/// atomically on macOS, so a reader sees the old bundle or the new one.
fn exchange_into_place(staged: &Path, dest: &Path) -> Result<()> {
    if std::fs::symlink_metadata(dest).is_err() {
        return std::fs::rename(staged, dest)
            .with_context(|| format!("moving the bundle to {}", dest.display()));
    }
    swap(staged, dest).with_context(|| format!("replacing {}", dest.display()))
}

#[cfg(target_os = "macos")]
fn swap(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let a = std::ffi::CString::new(a.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: both arguments are valid NUL-terminated paths.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Not atomic; only tests run this off macOS.
#[cfg(not(target_os = "macos"))]
fn swap(a: &Path, b: &Path) -> std::io::Result<()> {
    let mut aside = b.as_os_str().to_owned();
    aside.push(".kache-swap");
    std::fs::rename(b, &aside)?;
    std::fs::rename(a, b)?;
    std::fs::rename(&aside, a)
}

/// Store the job's files as one entry, unless a peer already stored or is
/// storing the key. `Ok(false)` when it was not ours to store.
fn publish(
    store: &Store,
    request: &PublishRustcDebugRequest,
    files: &[(PathBuf, String)],
) -> Result<bool> {
    let Some(_lock) = claim(store, &request.lock_key, &request.cache_key, PEER_WAIT)? else {
        return Ok(false);
    };
    store.put_rustc_with_compile_time(
        &request.cache_key,
        &request.crate_name,
        &request.crate_types,
        &request.features,
        &request.target,
        &request.profile,
        files,
        &request.stdout,
        &request.stderr,
        request.compile_time_ms,
        request.rustc_identity.as_deref(),
        crate::store::PutSource::Owned,
    )?;
    if let Err(error) = store.record_entry_unit(
        &request.cache_key,
        request.unit.as_deref().unwrap_or_default(),
        request.package.as_deref(),
    ) {
        tracing::debug!(
            "recording the unit of {}'s entry failed: {error}",
            request.crate_name
        );
    }
    Ok(true)
}

/// The lock the wrapper held, on `lock_key` (the shared key, which also
/// covers a width key), or `None` when `entry_key` is already stored. A peer
/// still holding the lock gets `wait` to finish.
fn claim(
    store: &Store,
    lock_key: &str,
    entry_key: &str,
    wait: Duration,
) -> Result<Option<KeyLock>> {
    let lock = match store.try_lock(lock_key)? {
        Some(lock) => lock,
        None => {
            store.wait_for_committed_with_timeout(lock_key, wait)?;
            match store.try_lock(lock_key)? {
                Some(lock) => lock,
                None => return Ok(None),
            }
        }
    };
    if store.contains(entry_key) {
        return Ok(None);
    }
    Ok(Some(lock))
}

/// Utility priority for the worker's own tar and store work, as for the
/// `dsymutil` [`dsymutil_command`] starts.
#[cfg(target_os = "macos")]
fn lower_thread_priority() {
    const QOS_CLASS_UTILITY: libc::c_uint = 0x11;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(
            qos_class: libc::c_uint,
            relative_priority: libc::c_int,
        ) -> libc::c_int;
    }
    // SAFETY: changes only the calling thread's scheduling class.
    let _ = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
}

#[cfg(not(target_os = "macos"))]
fn lower_thread_priority() {}

#[cfg(test)]
#[path = "debug_bundle_handoff/tests.rs"]
mod tests;
