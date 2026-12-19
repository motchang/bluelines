//! The CLI's side of the render server: talking to it over HTTP on the
//! loopback port, telling ours apart from anything else holding that port, and
//! starting, stopping or replacing it.
//!
//! Which server holds the port is answered by the server itself: `/health`
//! names the program, its version and the executable it runs from, and proves
//! it knows the token in this user's token file (see `auth`). Only a server
//! that has proved that is sent the token, a file path, or anything else of
//! the user's. Nothing is ever signalled: a pid is only a claim, and the
//! process making it may not be the one it names.

use std::cell::RefCell;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::Failure;
use crate::auth;

/// What `/health` says about the server that answered it.
#[derive(Debug, Default)]
pub struct Health {
    /// The file a bare `/` renders: the one the pane modes last opened.
    pub file: Option<String>,
    /// The most recent `/open` of any kind.
    pub recent: Option<String>,
    /// The server has been asked to stop and is about to let the port go.
    stopping: bool,
    identity: Option<Identity>,
}

/// The fields a blueline server adds to `/health` to say which binary it is.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    version: String,
    exe: Option<String>,
    proof: Option<String>,
}

/// Who holds the port, as far as `/health` can tell.
#[derive(Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nothing is listening on the port.
    Nobody,
    /// This very binary, at this version, knowing this user's token.
    Ours,
    /// Another blueline that knows this user's token: another version, or
    /// another copy of the binary. It renders with code this one does not
    /// have, so it is retired.
    OtherBlueline,
    /// Something that says it is blueline but cannot prove it knows the
    /// token: a blueline that keeps its token somewhere else (another
    /// `XDG_RUNTIME_DIR`, or a version that went by `TMPDIR`), one from
    /// before tokens, or a process
    /// that took the port to pass itself off as one. It is asked to stop, and
    /// told nothing else.
    Unverified,
    /// Something is on the port that does not say it is blueline.
    Unknown,
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl Health {
    /// Reads a `/health` body. Anything that is not a JSON object - a foreign
    /// server answering HTML, say - reads as a server that said nothing.
    pub fn parse(body: &str) -> Health {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(body) else {
            return Health::default();
        };
        let identity =
            (map.get("server").and_then(Value::as_str) == Some("blueline")).then(|| Identity {
                version: map
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                exe: non_empty_string(map.get("exe")),
                proof: non_empty_string(map.get("proof")),
            });
        Health {
            file: non_empty_string(map.get("file")),
            recent: non_empty_string(map.get("recent")),
            stopping: map.get("stopping").and_then(Value::as_bool) == Some(true),
            identity,
        }
    }

    /// The file to come back to for `--browser` with no file: the most recent
    /// one, or the current one from a server that does not report `recent`.
    pub fn recent_or_current(&self) -> Option<&str> {
        self.recent.as_deref().or(self.file.as_deref())
    }

    /// Who answered, given the challenge it was sent and the token it should
    /// know.
    fn holder(&self, own_exe: Option<&Path>, token: Option<&str>, challenge: &str) -> Holder {
        let Some(identity) = &self.identity else {
            return Holder::Unknown;
        };
        let proved = match (token, &identity.proof) {
            (Some(token), Some(proof)) => auth::proof_holds(token, challenge, proof),
            _ => false,
        };
        if !proved {
            return Holder::Unverified;
        }
        let same_exe = match (&identity.exe, own_exe) {
            (Some(theirs), Some(ours)) => same_file(Path::new(theirs), ours),
            _ => false,
        };
        if same_exe && identity.version == env!("CARGO_PKG_VERSION") {
            Holder::Ours
        } else {
            Holder::OtherBlueline
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// A reply: the status and the body as text.
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The render server on one loopback port.
pub struct Server {
    pub port: u16,
    pub base: String,
    /// The token, once the server on the port has proved it knows it. Until
    /// then nothing that needs it is sent.
    trusted: RefCell<Option<String>>,
}

/// Which reload channels `/open` should broadcast to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reload {
    /// Reload pages showing `?file=<path>`.
    pub file: bool,
    /// Reload bare `/` pages when `current` is true.
    pub current: bool,
}

impl Reload {
    pub const ALL: Reload = Reload {
        file: true,
        current: true,
    };
}

impl Server {
    pub fn new(port: u16) -> Server {
        Server {
            port,
            base: format!("http://127.0.0.1:{port}"),
            trusted: RefCell::new(None),
        }
    }

    fn agent(timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            // Every status is a reply worth reading: /open explains a 400 in
            // its body, and that body is what the user needs to see.
            .http_status_as_error(false)
            // CLI endpoints never redirect, and a foreign server's 3xx must
            // come back as a non-2xx reply rather than sending requests
            // elsewhere or failing on an https:// Location.
            .max_redirects(0)
            .max_redirects_will_error(false)
            // Loopback only. A proxy from the environment would carry these
            // requests somewhere that is not this machine's port.
            .proxy(None)
            .build()
            .into()
    }

    /// The Authorization header for a server that has proved itself.
    fn bearer(&self) -> Option<String> {
        self.trusted
            .borrow()
            .as_ref()
            .map(|token| format!("Bearer {token}"))
    }

    fn get(&self, path: &str, timeout: Duration) -> Option<Reply> {
        self.get_with(path, &[], timeout).ok()
    }

    fn get_with(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Reply, ureq::Error> {
        let mut request = Self::agent(timeout).get(format!("{}{path}", self.base));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(bearer) = self.bearer() {
            request = request.header("authorization", bearer);
        }
        let mut response = request.call()?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string()?;
        Ok(Reply { status, body })
    }

    fn post(&self, path: &str, body: &str, timeout: Duration) -> Option<Reply> {
        let mut request = Self::agent(timeout)
            .post(format!("{}{path}", self.base))
            .header("content-type", "application/json");
        if let Some(bearer) = self.bearer() {
            request = request.header("authorization", bearer);
        }
        let mut response = request.send(body).ok()?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().ok()?;
        Some(Reply { status, body })
    }

    /// Whether anything answers `/health` with a success.
    fn answers(&self, timeout: Duration) -> bool {
        self.get("/health", timeout).is_some_and(|r| r.success())
    }

    /// Who holds the port, sending it a fresh challenge. A server that answers
    /// it is trusted with the token from here on; any other is not, whatever
    /// was trusted before.
    pub fn holder(&self) -> Holder {
        self.trusted.replace(None);
        let challenge = auth::random_hex(16);
        let mut result = self.get_with(
            "/health",
            &[(auth::CHALLENGE_HEADER, &challenge)],
            Duration::from_secs(1),
        );
        if result.as_ref().is_err_and(is_closed_mid_reply) {
            // A server exiting right after accepting the socket closes before
            // replying; one retry distinguishes that from a listener that stays
            // up and drops connections.
            result = self.get_with(
                "/health",
                &[(auth::CHALLENGE_HEADER, &challenge)],
                Duration::from_secs(1),
            );
        }
        let reply = match result {
            Ok(reply) => reply,
            Err(err) if is_no_server(&err) => return Holder::Nobody,
            Err(_) => return Holder::Unknown,
        };
        if !reply.success() {
            return Holder::Unknown;
        }
        let health = Health::parse(&reply.body);
        // A server on its way out may already have removed its token file, and
        // would take any work handed to it down with it. Only an actual free
        // port counts, so saying this buys a process nothing.
        if health.stopping && self.wait_until_free() {
            return Holder::Nobody;
        }
        let token = auth::read_token(self.port);
        let own_exe = std::env::current_exe().ok();
        let holder = health.holder(own_exe.as_deref(), token.as_deref(), &challenge);
        if matches!(holder, Holder::Ours | Holder::OtherBlueline) {
            self.trusted.replace(token);
        }
        holder
    }

    /// The files `/health` reports, from a server that has proved itself, or
    /// none: the paths are the user's, and an unproved server would be making
    /// them up.
    pub fn files(&self) -> Health {
        if self.trusted.borrow().is_none() {
            return Health::default();
        }
        self.get("/health", Duration::from_secs(2))
            .filter(Reply::success)
            .map(|reply| Health::parse(&reply.body))
            .unwrap_or_default()
    }

    /// The log a server started from here writes to: `server.log` in a
    /// directory only this user can use. That is `$XDG_STATE_HOME/blueline`,
    /// else `~/.local/state/blueline`, and only without a home directory
    /// `blueline-<uid>` in `$TMPDIR` or `/tmp`.
    pub fn log_path() -> PathBuf {
        log_dir(
            std::env::var_os("XDG_STATE_HOME"),
            std::env::var_os("HOME"),
            std::env::var_os("TMPDIR"),
            current_uid(),
        )
        .join("server.log")
    }

    /// Makes sure the server on the port is this binary, starting it when the
    /// port is free and replacing another blueline that holds it. `/health`
    /// alone cannot tell one blueline from another, so without this it would
    /// hand back a server from another install for as long as that process
    /// lived - rendering with code this copy does not have, silently.
    pub fn ensure(&self) -> Result<(), Failure> {
        match self.holder() {
            Holder::Ours => return Ok(()),
            Holder::Nobody => {}
            Holder::OtherBlueline | Holder::Unverified => self.retire()?,
            Holder::Unknown => {
                // Not ours to stop, and not to be handed the user's file paths
                // either: it may be there to collect them.
                return Err(Failure::new(format!(
                    "something on port {} does not say it is blueline - not sending it anything; stop that process, or set BLUELINE_PORT to another port",
                    self.port
                )));
            }
        }
        self.start()
    }

    fn start(&self) -> Result<(), Failure> {
        let log = Self::log_path();
        let not_started = || {
            Failure::new(format!(
                "server did not start on {} - see {}",
                self.base,
                log.display()
            ))
        };
        let exe = std::env::current_exe().map_err(|_| not_started())?;
        let output = open_log(&log)
            .map_err(|e| Failure::new(format!("cannot open {}: {e}", log.display())))?;
        let errors = output.try_clone().map_err(|_| not_started())?;
        // Its own process group, so that a Ctrl-C in the terminal that started
        // it does not take the shared server down with this command.
        let mut child = Command::new(exe)
            .arg("serve")
            .arg("--port")
            .arg(self.port.to_string())
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .process_group(0)
            .spawn()
            .map_err(|_| not_started())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.answers(Duration::from_secs(1)) {
                break;
            }
            // A server that has already exited - the port taken by something
            // that does not speak HTTP, say - will not come up by waiting.
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            sleep(Duration::from_millis(100));
        }
        // Whatever answers now has to prove it is the server just started -
        // or one another run started a moment earlier, which is as good - and
        // not something that took the port while this one was starting.
        match self.holder() {
            Holder::Ours => Ok(()),
            Holder::Nobody => Err(not_started()),
            _ => Err(Failure::new(format!(
                "the server that answers on {} is not the one blueline just started and cannot prove it is yours - stop it, or set BLUELINE_PORT to another port",
                self.base
            ))),
        }
    }

    /// Asks the server on the port to stop and waits for the port to come
    /// free, which it has to before a replacement can bind it. The token goes
    /// only to a server that has proved itself; one that has not is asked
    /// without it, which a blueline from before tokens still honours.
    fn retire(&self) -> Result<(), Failure> {
        let asked = self
            .post("/shutdown", "{}", Duration::from_secs(2))
            .is_some_and(|r| r.success());
        self.trusted.replace(None);
        // No answer from a port that has meanwhile come free: another run
        // stopped the server first.
        if !asked && !self.answers(Duration::from_millis(500)) {
            return Ok(());
        }
        if !asked {
            return Err(Failure::new(format!(
                "the server on port {port} would not stop - it may be a blueline that keeps its token somewhere else (an older version, or one started with another XDG_RUNTIME_DIR), or a process passing itself off as one; stop it by hand (`lsof -nP -iTCP:{port} -sTCP:LISTEN` shows its pid), or set BLUELINE_PORT to another port",
                port = self.port
            )));
        }
        if self.wait_until_free() {
            return Ok(());
        }
        Err(Failure::new(format!(
            "the server on {} did not stop",
            self.port
        )))
    }

    /// Waits a few seconds for the port to stop answering; whether it did.
    fn wait_until_free(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !self.answers(Duration::from_millis(500)) {
                return true;
            }
            sleep(Duration::from_millis(200));
        }
        false
    }

    /// Stops whatever blueline holds the port. Ok(false) when there was none.
    pub fn stop(&self) -> Result<bool, Failure> {
        match self.holder() {
            Holder::Nobody => Ok(false),
            Holder::Ours | Holder::OtherBlueline | Holder::Unverified => {
                self.retire().map(|()| true)
            }
            Holder::Unknown => Err(Failure::new(format!(
                "something on {} does not say it is blueline - not stopping it; stop that process by hand",
                self.port
            ))),
        }
    }

    /// The refusal for a call that needs a server that has proved itself.
    fn unproved(&self) -> Failure {
        Failure::new(format!(
            "the render server on {} has not proved it is yours - not sending it anything",
            self.port
        ))
    }

    /// Registers a file with the server and reloads whichever channels `reload`
    /// selects. `current: false` registers it without making it the file a bare
    /// `/` follows - see the browser path for why. Suppressing the channel a
    /// reused preview tab is subscribed to avoids racing a server-side SSE
    /// reload against explicit navigation while still notifying other channels.
    pub fn open(&self, file: &Path, current: bool, reload: Reload) -> Result<(), Failure> {
        if self.trusted.borrow().is_none() {
            return Err(self.unproved());
        }
        let body = serde_json::json!({
            "path": file.to_string_lossy(),
            "current": current,
            "reload": reload.file,
            "reload_current": reload.current,
        })
        .to_string();
        let Some(reply) = self.post("/open", &body, Duration::from_secs(10)) else {
            // No reply is not the same as nothing having happened: the server
            // sets the file and broadcasts the reload before it answers.
            return Err(Failure::new(format!(
                "no reply from the render server on {} - {} may already have reached it",
                self.base,
                file.display()
            )));
        };
        open_outcome(&reply.body).map_err(|reason| {
            Failure::new(format!(
                "the render server on {} would not take {} - {reason}",
                self.port,
                file.display()
            ))
        })
    }

    /// How many browser tabs have this file open, or 0 when that cannot be
    /// told - a silence has to read as "no tabs" so that the preview happens.
    pub fn tab_viewers(&self, file: &Path) -> u64 {
        if self.trusted.borrow().is_none() {
            return 0;
        }
        let path = format!("/viewers?file={}", uri_encode(&file.to_string_lossy()));
        self.get(&path, Duration::from_secs(2))
            .filter(Reply::success)
            .and_then(|r| serde_json::from_str::<Value>(&r.body).ok())
            .and_then(|v| v.get("count").and_then(Value::as_u64))
            .unwrap_or(0)
    }

    /// A single-use ticket that lets one browser read pages.
    fn ticket(&self) -> Result<String, Failure> {
        if self.trusted.borrow().is_none() {
            return Err(self.unproved());
        }
        self.post("/ticket", "{}", Duration::from_secs(2))
            .filter(Reply::success)
            .and_then(|r| serde_json::from_str::<Value>(&r.body).ok())
            .and_then(|v| non_empty_string(v.get("ticket")))
            .ok_or_else(|| {
                Failure::new(format!(
                    "the render server on {} gave no ticket for a preview",
                    self.port
                ))
            })
    }

    /// The URL of one preview surface, `pane` or `tab`, with the file in the
    /// query rather than left to whatever the server thinks is current. That is
    /// what lets several previews show different files at once. Each URL
    /// carries a fresh ticket, which the server swaps for a cookie and drops
    /// from the address on the first visit.
    pub fn preview_url(&self, file: &Path, surface: &str) -> Result<String, Failure> {
        Ok(format!(
            "{}/?file={}&surface={surface}&ticket={}",
            self.base,
            uri_encode(&file.to_string_lossy()),
            self.ticket()?
        ))
    }
}

/// Whether a `ureq` error means nothing is listening on the port, as opposed
/// to a listener that spoke another protocol, stalled, or sent an unreadable
/// body.
fn is_no_server(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(e) => e.kind() == io::ErrorKind::ConnectionRefused,
        _ => false,
    }
}

/// Whether the peer closed or reset the socket before sending a reply.
fn is_closed_mid_reply(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Io(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            )
    )
}

/// Reads an `/open` reply. Only an object with `ok: true` is consent; anything
/// else is a refusal, with the server's `error` as the reason when it gave one
/// and the start of the body when it did not - a foreign server owes us no JSON.
fn open_outcome(body: &str) -> Result<(), String> {
    let parsed = serde_json::from_str::<Value>(body).ok();
    if let Some(Value::Object(map)) = &parsed {
        if map.get("ok") == Some(&Value::Bool(true)) {
            return Ok(());
        }
        match map.get("error") {
            Some(Value::String(s)) if !s.is_empty() => return Err(s.clone()),
            Some(Value::Null | Value::Bool(false)) | None => {}
            Some(Value::String(_)) => {}
            Some(other) => return Err(other.to_string()),
        }
        // A JSON object with no reason in it falls through to the body itself.
    }
    let first_line: String = body
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    if first_line.is_empty() {
        Err("it refused and said nothing about why".to_owned())
    } else {
        Err(first_line)
    }
}

/// Percent-encodes everything but the unreserved characters, as jq's `@uri`
/// does. A path may hold spaces, and a `&` or `#` in one would otherwise end
/// the query or the URL early.
pub fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The directory [`Server::log_path`] puts the log in. Relative values are
/// ignored, as the XDG base directory spec asks.
fn log_dir(
    state_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    tmpdir: Option<std::ffi::OsString>,
    uid: u32,
) -> PathBuf {
    let absolute = |value: Option<std::ffi::OsString>| {
        value.map(PathBuf::from).filter(|path| path.is_absolute())
    };
    if let Some(state) = absolute(state_home) {
        return state.join("blueline");
    }
    if let Some(home) = absolute(home) {
        return home.join(".local/state/blueline");
    }
    absolute(tmpdir)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(format!("blueline-{uid}"))
}

fn current_uid() -> u32 {
    // SAFETY: geteuid takes no arguments, cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

/// Opens the server log for appending, refusing anything another user could
/// have planted. Its directory is created private (0700) or must already be a
/// real directory of ours, which is then made private; the log itself is
/// created 0600, never opened through a symlink, and must be a regular file of
/// ours. A shared `/tmp` is the case this is for: there, someone else could
/// otherwise pre-create the log to read it, or point it somewhere with a link.
fn open_log(path: &Path) -> io::Result<File> {
    let uid = current_uid();
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("the log path has no directory"))?;
    private_dir(dir, uid)?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(io::Error::other("not a regular file of this user's"));
    }
    Ok(file)
}

/// Makes sure `dir` is a real directory that `uid` owns and only it can use,
/// creating it 0700 if it is missing and tightening it if it is ours.
fn private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Err(error) = DirBuilder::new().mode(0o700).create(dir) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err(io::Error::other(format!(
            "{} is not a directory of this user's",
            dir.display()
        )));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_dir_prefers_per_user_locations() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            log_dir(os("/state"), os("/home/me"), os("/tmp/x"), 7),
            PathBuf::from("/state/blueline")
        );
        assert_eq!(
            log_dir(os("rel"), os("/home/me"), None, 7),
            PathBuf::from("/home/me/.local/state/blueline")
        );
        assert_eq!(
            log_dir(None, None, os("/var/tmp"), 7),
            PathBuf::from("/var/tmp/blueline-7")
        );
        assert_eq!(
            log_dir(None, os(""), None, 7),
            PathBuf::from("/tmp/blueline-7")
        );
    }

    #[test]
    fn open_log_creates_private_dir_and_file() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("a/blueline/server.log");
        drop(open_log(&log).unwrap());
        let dir_mode = std::fs::metadata(log.parent().unwrap()).unwrap().mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&log).unwrap().mode() & 0o777, 0o600);
        // Reopening appends to the same file.
        drop(open_log(&log).unwrap());
    }

    #[test]
    fn open_log_tightens_an_existing_dir_of_ours() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("blueline");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
        drop(open_log(&dir.join("server.log")).unwrap());
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn open_log_refuses_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        let dir = root.path().join("blueline");
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("server.log")).unwrap();
        assert!(open_log(&dir.join("server.log")).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        let linked = root.path().join("linked");
        std::os::unix::fs::symlink(&dir, &linked).unwrap();
        assert!(open_log(&linked.join("server.log")).is_err());
    }

    #[test]
    fn uri_encoding_matches_jq() {
        assert_eq!(uri_encode("/a b/c&d#e.md"), "%2Fa%20b%2Fc%26d%23e.md");
        assert_eq!(uri_encode("日本.md"), "%E6%97%A5%E6%9C%AC.md");
        assert_eq!(uri_encode("A-z_0.9~"), "A-z_0.9~");
    }

    #[test]
    fn nothing_is_sent_to_an_unproved_server() {
        let server = Server::new(9);
        assert!(server.preview_url(Path::new("/a.md"), "pane").is_err());
        assert!(server.open(Path::new("/a.md"), true, Reload::ALL).is_err());
        assert_eq!(server.tab_viewers(Path::new("/a.md")), 0);
        assert!(server.files().file.is_none());
    }

    #[test]
    fn health_reads_files_and_identity() {
        let h = Health::parse(r#"{"ok":true,"file":"/a.md","recent":null}"#);
        assert_eq!(h.file.as_deref(), Some("/a.md"));
        assert_eq!(h.recent_or_current(), Some("/a.md"));
        assert_eq!(h.holder(None, None, "c"), Holder::Unknown);

        let h = Health::parse("<html>");
        assert!(h.file.is_none());
        assert_eq!(h.holder(None, None, "c"), Holder::Unknown);
    }

    #[test]
    fn health_reads_stopping_only_when_true() {
        assert!(Health::parse(r#"{"server":"blueline","stopping":true}"#).stopping);
        assert!(!Health::parse(r#"{"server":"blueline","stopping":"yes"}"#).stopping);
        assert!(!Health::parse(r#"{"server":"blueline"}"#).stopping);
    }

    #[test]
    fn holder_needs_proof_then_compares_exe_and_version() {
        let exe = std::env::current_exe().unwrap();
        let token = auth::new_token();
        let challenge = auth::random_hex(16);
        let body = |version: &str, exe: &str, proof: &str| {
            serde_json::json!({
                "ok": true, "server": "blueline", "version": version,
                "exe": exe, "proof": proof,
            })
            .to_string()
        };
        let proof = auth::proof(&token, &challenge);
        let own = exe.to_string_lossy();
        let holder = |body: &str, token: Option<&str>| {
            Health::parse(body).holder(Some(&exe), token, &challenge)
        };

        let ours = body(env!("CARGO_PKG_VERSION"), &own, &proof);
        assert_eq!(holder(&ours, Some(&token)), Holder::Ours);
        // The same answer means nothing without the token to check it by, or
        // checked by another token.
        assert_eq!(holder(&ours, None), Holder::Unverified);
        assert_eq!(holder(&ours, Some(&auth::new_token())), Holder::Unverified);
        // A proof for another challenge is a replay.
        let replayed = body(env!("CARGO_PKG_VERSION"), &own, &auth::proof(&token, "old"));
        assert_eq!(holder(&replayed, Some(&token)), Holder::Unverified);
        let unproved = body(env!("CARGO_PKG_VERSION"), &own, "");
        assert_eq!(holder(&unproved, Some(&token)), Holder::Unverified);

        let older = body("0.0.0-old", &own, &proof);
        assert_eq!(holder(&older, Some(&token)), Holder::OtherBlueline);
        let elsewhere = body(env!("CARGO_PKG_VERSION"), "/elsewhere/blueline", &proof);
        assert_eq!(holder(&elsewhere, Some(&token)), Holder::OtherBlueline);
    }

    #[test]
    fn open_reply_is_consent_only_when_ok_is_true() {
        assert_eq!(open_outcome(r#"{"ok":true,"file":"/a.md"}"#), Ok(()));
        assert_eq!(
            open_outcome(r#"{"ok":false,"error":"not markdown"}"#),
            Err("not markdown".to_owned())
        );
        // A string "true" is not consent.
        assert!(open_outcome(r#"{"ok":"true"}"#).is_err());
        assert_eq!(open_outcome("forbidden"), Err("forbidden".to_owned()));
        assert_eq!(
            open_outcome(""),
            Err("it refused and said nothing about why".to_owned())
        );
        let long = "x".repeat(500);
        assert_eq!(open_outcome(&long).unwrap_err().len(), 200);
    }

    fn drain_request(stream: &std::net::TcpStream) {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
        }
    }

    #[test]
    fn non_2xx_health_reply_is_unknown_not_nobody() {
        use std::io::Write;
        use std::net::TcpListener;

        for (status, extra_header) in [
            ("302 Found", "location: https://127.0.0.1/login\r\n"),
            ("302 Found", "location: /login\r\n"),
            ("404 Not Found", ""),
            ("401 Unauthorized", ""),
            ("500 Internal Server Error", ""),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let status_line = status.to_owned();
            let extra = extra_header.to_owned();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                drain_request(&stream);
                let reply = format!(
                    "HTTP/1.1 {status_line}\r\n{extra}content-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes());
            });

            let server = Server::new(port);
            assert_eq!(server.holder(), Holder::Unknown, "status: {status}");
            assert!(server.bearer().is_none(), "status: {status}");
            handle.join().unwrap();
        }
    }

    #[test]
    fn unused_port_is_nobody() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = Server::new(port);
        assert_eq!(server.holder(), Holder::Nobody);
        assert!(server.bearer().is_none());
    }

    #[test]
    fn non_http_and_unreadable_health_replies_are_unknown() {
        use std::io::Write;
        use std::net::TcpListener;

        let cases: [(&str, bool, usize, &[u8]); 4] = [
            ("ssh banner", false, 1, b"SSH-2.0-OpenSSH_9.9\r\n"),
            ("redis error", true, 1, b"-ERR unknown command\r\n"),
            ("immediate close", false, 2, b""),
            (
                "non-utf8 body",
                true,
                1,
                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n\xff\xfe",
            ),
        ];

        for (label, read_first, accepts, payload) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let bytes = payload.to_vec();
            let handle = std::thread::spawn(move || {
                for _ in 0..accepts {
                    let (mut stream, _) = listener.accept().unwrap();
                    if read_first {
                        drain_request(&stream);
                    }
                    if !bytes.is_empty() {
                        let _ = stream.write_all(&bytes);
                    }
                }
            });

            let server = Server::new(port);
            assert_eq!(server.holder(), Holder::Unknown, "case: {label}");
            assert!(server.bearer().is_none(), "case: {label}");
            handle.join().unwrap();
        }
    }

    #[test]
    fn exiting_listener_becomes_nobody_on_retry() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Simulate a server exiting right after accepting the connection:
            // close the socket without replying and release the listening port.
            drop(stream);
            drop(listener);
        });

        let server = Server::new(port);
        assert_eq!(server.holder(), Holder::Nobody);
        assert!(server.bearer().is_none());
        handle.join().unwrap();
    }

    #[test]
    fn oversized_health_body_is_unknown() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // ureq's default read_to_string limit is 10 MiB.
        let total = 11 * 1024 * 1024;
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            drain_request(&stream);
            let head =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {total}\r\nconnection: close\r\n\r\n");
            if stream.write_all(head.as_bytes()).is_ok() {
                let chunk = vec![b'a'; 64 * 1024];
                let mut remaining = total;
                while remaining > 0 {
                    let n = remaining.min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    remaining -= n;
                }
            }
        });

        let server = Server::new(port);
        assert_eq!(server.holder(), Holder::Unknown);
        assert!(server.bearer().is_none());
        handle.join().unwrap();
    }

    #[test]
    fn stalled_service_is_unknown() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::mpsc;

        let cases: [(&str, bool, &[u8]); 2] = [
            ("never replies", false, b""),
            (
                "stalls after headers",
                true,
                b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n",
            ),
        ];

        for (label, read_first, partial) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let bytes = partial.to_vec();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                if read_first {
                    drain_request(&stream);
                }
                if !bytes.is_empty() {
                    let _ = stream.write_all(&bytes);
                }
                let _ = done_rx.recv();
            });

            let server = Server::new(port);
            assert_eq!(server.holder(), Holder::Unknown, "case: {label}");
            assert!(server.bearer().is_none(), "case: {label}");
            let _ = done_tx.send(());
            handle.join().unwrap();
        }
    }
}
