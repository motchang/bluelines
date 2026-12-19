//! Integration tests for the CLI: each test runs the `blueline` binary against
//! its own render server on a free port, with stand-ins for the programs it
//! drives - `open` / `xdg-open`, `herdr` and `terminal-browser` - written as
//! small sh scripts that keep their state in files.

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

/// The browser opener: records the URL it was asked to open.
const OPENER: &str = r#"#!/bin/sh
printf '%s\n' "$1" >> "$FAKE_DIR/opened"
"#;

/// A browser opener that always fails with exit status 1.
const FAILING_OPENER: &str = r#"#!/bin/sh
exit 1
"#;

/// terminal-browser. Each browser is a file `browsers/<key>` whose first line
/// is `<herdr tab> <pane>` and whose other lines are `<tab id> <url>`. `open`
/// refuses every option, as the real one does those it does not know, and
/// blueline passes it none.
const TERMINAL_BROWSER: &str = r#"#!/bin/sh
d="$FAKE_DIR/browsers"
mkdir -p "$d"
cmd=$1; shift
case $cmd in
  ls)
    printf '{"browsers":['
    sep=''
    for f in "$d"/*; do
      [ -f "$f" ] || continue
      case $f in *.pending|*.wait) continue ;; esac
      if [ -f "$f.wait" ]; then
        left=$(cat "$f.wait")
        if [ "$left" -le 1 ]; then
          mv "$f.pending" "$f"
          rm -f "$f.wait"
        else
          printf '%s\n' "$((left - 1))" > "$f.wait"
        fi
      fi
      key=$(basename "$f")
      read -r tab pane < "$f"
      printf '%s{"key":"%s","pane":{"tab":"%s","pane":"%s"},"tabs":[' "$sep" "$key" "$tab" "$pane"
      tsep=''
      active=true
      tail -n +2 "$f" | while read -r id url; do
        printf '%s{"id":%s,"url":"%s","targetId":"T%s","active":%s}' "$tsep" "$id" "$url" "$id" "$active"
        tsep=','
        active=false
      done
      printf ']}'
      sep=','
    done
    printf ']}\n'
    ;;
  open)
    for arg in "$@"; do
      case $arg in
        -*) printf 'terminal-browser: unknown option %s\n' "$arg" >&2; exit 1 ;;
      esac
    done
    printf '%s %s\n1 %s\n' "$HERDR_TAB_ID" "$HERDR_PANE_ID" "$1" > "$d/k$HERDR_PANE_ID"
    ;;
  new-tab)
    key=$2; url=$3
    n=$(wc -l < "$d/$key")
    printf '%s %s\n' "$((n + 100))" "$url" >> "$d/$key"
    ;;
  action)
    [ "$1" = --follow ] && shift
    key=$2; tab=$4; shift 4
    [ "$1" = -- ] && shift
    f="$d/$key"
    case $1 in
      eval)
        case $2 in
          *location.replace*)
            url=$(printf '%s' "$2" | sed 's/.*replace("\([^"]*\)").*/\1/')
            awk -v t="$tab" -v u="$url" 'NR > 1 && $1 == t { $2 = u } { print }' "$f" > "$f.new"
            if [ -n "${FAKE_NAVIGATE_POLLS:-}" ] && [ "$FAKE_NAVIGATE_POLLS" -gt 0 ]; then
              mv "$f.new" "$f.pending"
              printf '%s\n' "$FAKE_NAVIGATE_POLLS" > "$f.wait"
            else
              mv "$f.new" "$f"
            fi
            printf 'true\n'
            ;;
          *__bluelineNav*)
            res=true
            [ -f "$f.wait" ] && res=false
            if [ -n "${AGENT_BROWSER_JSON:-}" ]; then
              printf '{"success":true,"data":{"result":%s}}\n' "$res"
            else
              printf '%s\n' "$res"
            fi
            ;;
          *) printf 'ACTION %s\n' "$*" ;;
        esac
        ;;
      tab)
        awk -v t="$tab" 'NR == 1 || $1 != t' "$f" > "$f.new"
        mv "$f.new" "$f"
        [ "$(wc -l < "$f")" -gt 1 ] || rm -f "$f"
        ;;
      done) ;;
      *) printf 'ACTION %s\n' "$*" ;;
    esac
    ;;
esac
"#;

/// herdr. Panes are files under `panes/`: `<pane>.url` and `<pane>.tb` hold the
/// URL and the terminal-browser a split was given, `<pane>.label` its label.
/// `run` runs the line it is given as the pane's shell would, and like the real
/// one succeeds whatever becomes of it.
const HERDR: &str = r#"#!/bin/sh
d="$FAKE_DIR/panes"
b="$FAKE_DIR/browsers"
mkdir -p "$d" "$b"
shift
cmd=$1; shift
case $cmd in
  split)
    n=$(ls "$d" | grep -c '\.url$')
    pane="p$((n + 10))"
    for arg in "$@"; do
      case $arg in
        BLUELINE_URL=*) printf '%s\n' "${arg#BLUELINE_URL=}" > "$d/$pane.url" ;;
        BLUELINE_TB=*) printf '%s\n' "${arg#BLUELINE_TB=}" > "$d/$pane.tb" ;;
      esac
    done
    printf '{"result":{"pane":{"pane_id":"%s"}}}\n' "$pane"
    ;;
  rename) printf '%s\n' "$2" > "$d/$1.label" ;;
  run)
    BLUELINE_URL=$(cat "$d/$1.url") BLUELINE_TB=$(cat "$d/$1.tb") HERDR_PANE_ID=$1 sh -c "$2"
    exit 0
    ;;
  close) rm -f "$b/k$1" ;;
  get)
    label=$(cat "$d/$1.label" 2>/dev/null)
    printf '{"result":{"pane":{"label":"%s"}}}\n' "$label"
    ;;
esac
"#;

/// The stand-ins, written once for the whole test binary: `none` holds
/// nothing, `plain` the openers, `herdr` the openers plus herdr and
/// terminal-browser. They keep their state under `$FAKE_DIR`, so every test
/// can share them.
///
/// Writing them per test raced: while one test held a script open for
/// writing, another test's fork could inherit that descriptor until its exec,
/// and running the script then failed with ETXTBSY ("Text file busy"). Every
/// test calls `Env::new` before it spawns anything, and the `OnceLock` makes
/// them all wait here, so no fork can happen while a script is being written.
/// A static is never dropped, so the directory is left in Cargo's target
/// tmp directory, which `cargo clean` removes.
fn stand_ins() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let openers = [("open", OPENER), ("xdg-open", OPENER)];
        let failing_openers = [("open", FAILING_OPENER), ("xdg-open", FAILING_OPENER)];
        let herdr = [("terminal-browser", TERMINAL_BROWSER), ("herdr", HERDR)];
        let sets: [(&str, &[(&str, &str)]); 4] = [
            ("none", &[]),
            ("plain", &openers),
            ("failing", &failing_openers),
            ("herdr", &[openers.as_slice(), herdr.as_slice()].concat()),
        ];
        for (set, scripts) in sets {
            let bin = dir.path().join(set);
            fs::create_dir(&bin).unwrap();
            for (name, body) in scripts {
                let path = bin.join(name);
                fs::write(&path, body).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        dir
    })
    .path()
}

/// A free port, chosen by binding to port 0. A test that needs to hold the
/// port itself keeps the listener rather than binding the number again later,
/// when an outgoing connection may have been given it in the meantime.
fn free_port() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

/// A scratch directory, the stand-ins on PATH, and a free port for the
/// server. The server is stopped when this is dropped.
struct Env {
    dir: tempfile::TempDir,
    bin: PathBuf,
    port: u16,
    herdr: bool,
    /// PATH beyond the stand-ins, which the opener test empties: the machine
    /// may have a real `open` or `xdg-open`.
    system_path: &'static str,
}

impl Env {
    fn new(herdr: bool) -> Env {
        let bin = stand_ins().join(if herdr { "herdr" } else { "plain" });
        let dir = tempfile::tempdir().unwrap();
        let port = free_port().local_addr().unwrap().port();
        Env {
            dir,
            bin,
            port,
            herdr,
            system_path: ":/usr/bin:/bin",
        }
    }

    /// An `Env` whose port is held by the returned listener, for a test that
    /// plays the process already on the port.
    fn with_listener() -> (Env, TcpListener) {
        Self::with_listener_in(false)
    }

    fn with_listener_in(herdr: bool) -> (Env, TcpListener) {
        let mut env = Env::new(herdr);
        let listener = free_port();
        env.port = listener.local_addr().unwrap().port();
        (env, listener)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes a markdown file in the scratch directory.
    fn markdown(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, format!("# {name}\n")).unwrap();
        path.canonicalize().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_blueline"));
        // Only the stand-ins and the basic tools they use, so that a real
        // herdr or terminal-browser on the machine is never reached.
        command
            .args(args)
            .env(
                "PATH",
                format!("{}{}", self.bin.display(), self.system_path),
            )
            .env("BLUELINE_PORT", self.port.to_string())
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env("TMPDIR", self.dir.path())
            .env("XDG_STATE_HOME", self.dir.path())
            .env("FAKE_DIR", self.dir.path())
            .env_remove("HERDR_TAB_ID")
            .env_remove("HERDR_PANE_ID");
        if self.herdr {
            command.env("HERDR_TAB_ID", "t1").env("HERDR_PANE_ID", "p1");
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs and expects success, returning stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "blueline {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Runs and expects failure, returning stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "blueline {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// The URLs the opener was handed, without their tickets.
    fn opened(&self) -> Vec<String> {
        fs::read_to_string(self.path("opened"))
            .unwrap_or_default()
            .lines()
            .map(without_ticket)
            .collect()
    }

    /// The fake browsers, as `key: first line, tab lines...`.
    fn browsers(&self) -> Vec<(String, String)> {
        let Ok(entries) = fs::read_dir(self.path("browsers")) else {
            return Vec::new();
        };
        let mut all: Vec<(String, String)> = entries
            .map(|e| {
                let e = e.unwrap();
                let tabs: String = fs::read_to_string(e.path())
                    .unwrap()
                    .lines()
                    .map(|line| format!("{}\n", without_ticket(line)))
                    .collect();
                (e.file_name().to_string_lossy().into_owned(), tabs)
            })
            .collect();
        all.sort();
        all
    }

    fn url(&self, file: &Path, surface: &str) -> String {
        let encoded: String = file
            .to_string_lossy()
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        format!(
            "http://127.0.0.1:{}/?file={encoded}&surface={surface}",
            self.port
        )
    }
}

/// A preview URL less its single-use ticket, which is different every run.
/// Every ticket is the last parameter and 64 hex digits long.
fn without_ticket(line: &str) -> String {
    match line.find("&ticket=") {
        Some(at) => {
            let ticket = &line[at + "&ticket=".len()..];
            assert_eq!(ticket.len(), 64, "{line}");
            assert!(ticket.bytes().all(|b| b.is_ascii_hexdigit()), "{line}");
            line[..at].to_owned()
        }
        None => line.to_owned(),
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self
            .command(&["--stop"])
            .env_remove("HERDR_TAB_ID")
            .output();
    }
}

#[test]
fn previews_in_a_browser_tab_and_stops() {
    let env = Env::new(false);
    let file = env.markdown("a b.md");
    let out = env.ok(&[file.to_str().unwrap()]);
    assert_eq!(
        out,
        format!("blueline: previewing {} in a browser tab\n", file.display())
    );
    assert_eq!(env.opened(), vec![env.url(&file, "tab")]);

    // With no file, --browser comes back to the latest one.
    env.ok(&["--browser"]);
    assert_eq!(env.opened().len(), 2);

    let out = env.ok(&["--stop"]);
    assert_eq!(
        out,
        format!("blueline: stopped the server on {}\n", env.port)
    );
    let out = env.ok(&["--stop"]);
    assert_eq!(out, format!("blueline: no server on {}\n", env.port));
}

#[test]
fn another_tmpdir_finds_the_same_server() {
    // A sandboxed agent, a terminal multiplexer or a per-directory environment
    // can each hand the CLI its own TMPDIR. The token is not kept under it, so
    // the server one of them started is still recognised from the others.
    // Without XDG_RUNTIME_DIR the token goes to this user's real temporary
    // directory; its name carries this test's port, and stopping removes it.
    let env = Env::new(false);
    let file = env.markdown("a.md");
    let elsewhere = tempfile::tempdir().unwrap();
    let run = |tmpdir: &Path, args: &[&str]| {
        let out = env
            .command(args)
            .env_remove("XDG_RUNTIME_DIR")
            .env("TMPDIR", tmpdir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "blueline {args:?} with TMPDIR={}: {}",
            tmpdir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    run(env.dir.path(), &[file.to_str().unwrap()]);
    run(elsewhere.path(), &[file.to_str().unwrap()]);
    assert_eq!(env.opened().len(), 2);
    assert_eq!(
        run(elsewhere.path(), &["--stop"]),
        format!("blueline: stopped the server on {}\n", env.port)
    );
}

#[test]
fn uppercase_markdown_names_reach_preview_validation() {
    let directory = tempfile::tempdir().unwrap();
    let invoke = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_blueline"))
            .env_clear()
            .current_dir(directory.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let name = "README.MD";
    assert_eq!(invoke(&[name]), "blueline: no such file: README.MD\n");
    let msg = invoke(&["--term", name]);
    assert!(msg.contains("outside a herdr session"), "{msg}");
}

#[test]
fn surplus_browser_argument_points_to_browser_usage() {
    let output = Command::new(env!("CARGO_BIN_EXE_blueline"))
        .env_clear()
        .args(["--browser", "a.md", "b.md"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "blueline: unexpected argument after the file: b.md - flags go first ('blueline --browser <file.md>')\n"
    );
}

#[test]
fn reports_what_cannot_be_previewed() {
    let env = Env::new(false);
    let err = env.fails(&["--browser"]);
    assert_eq!(
        err,
        "blueline: nothing is being previewed - run 'blueline <file.md>'\n"
    );
    let missing = env.path("missing.md");
    let err = env.fails(&[missing.to_str().unwrap()]);
    assert_eq!(
        err,
        format!("blueline: no such file: {}\n", missing.display())
    );

    let text = env.path("notes.txt");
    fs::write(&text, "plain").unwrap();
    let err = env.fails(&["--browser", text.to_str().unwrap()]);
    assert!(err.contains("would not take"), "{err}");

    let err = env.fails(&["--term", "a.md"]);
    assert!(
        err.contains("outside a herdr session there is none"),
        "{err}"
    );
    let err = env.fails(&["--", "snapshot"]);
    assert!(err.contains("'snapshot' would be run against"), "{err}");
    let err = env.fails(&["--pane"]);
    assert!(err.contains("--pane needs a herdr pane"), "{err}");
}

#[test]
fn refuses_without_an_opener() {
    let mut env = Env::new(false);
    env.system_path = "";
    env.bin = stand_ins().join("none");
    let file = env.markdown("a.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(
        err.contains("neither open nor xdg-open is on PATH"),
        "{err}"
    );
    assert!(!err.contains("ticket="), "{err}");
    assert!(!err.contains("http://"), "{err}");
    // Refusing for lack of an opener should not leave a render server running.
    assert_eq!(
        env.ok(&["--stop"]),
        format!("blueline: no server on {}\n", env.port)
    );
}

#[test]
fn opener_failure_does_not_print_live_ticket() {
    let mut env = Env::new(false);
    env.system_path = "";
    env.bin = stand_ins().join("failing");
    let file = env.markdown("a.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("could not open the preview for"), "{err}");
    assert!(err.contains("exit status 1"), "{err}");
    assert!(!err.contains("ticket="), "{err}");
    assert!(!err.contains("http://"), "{err}");
}

/// An authenticated mock blueline server on `env`'s port: writes a matching
/// token file under `env`'s `XDG_RUNTIME_DIR`, answers `/health` with valid
/// HMAC proof for the `blueline` binary, responds to `/viewers`, `/open`,
/// `/ticket`, and `/shutdown`, and records every `(request_line, body)` pair.
fn mock_blueline(
    env: &Env,
    listener: TcpListener,
    viewers: u64,
    accept_open: bool,
) -> std::sync::mpsc::Receiver<(String, String)> {
    use hmac::{Hmac, KeyInit, Mac};
    use std::io::{BufRead, BufReader, Write};

    let token = "a".repeat(64);
    let uid = unsafe { libc::geteuid() };
    let state_dir = env.dir.path().join(format!("blueline-{uid}"));
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let token_path = state_dir.join(format!("server-{}.token", env.port));
    fs::write(&token_path, &token).unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

    let (seen, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut first = String::new();
            let mut challenge = None;
            let mut content_length: usize = 0;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut first).unwrap_or_default();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, val)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("x-blueline-challenge") {
                        challenge = Some(val.trim().to_owned());
                    } else if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut req_body = Vec::new();
            if content_length > 0 {
                use std::io::Read;
                req_body.resize(content_length, 0);
                let _ = reader.read_exact(&mut req_body);
            }
            let line = first.trim().to_owned();
            let _ = seen.send((
                line.clone(),
                String::from_utf8_lossy(&req_body).into_owned(),
            ));

            let (status, body, stop) = if line.starts_with("GET /health ") {
                let mut obj = serde_json::json!({
                    "ok": true,
                    "server": "blueline",
                    "version": env!("CARGO_PKG_VERSION"),
                    "exe": env!("CARGO_BIN_EXE_blueline"),
                });
                if let Some(c) = challenge {
                    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).unwrap();
                    mac.update(b"blueline health v1\n");
                    mac.update(c.as_bytes());
                    let proof: String = mac
                        .finalize()
                        .into_bytes()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    obj["proof"] = proof.into();
                }
                ("200 OK", obj.to_string(), false)
            } else if line.starts_with("GET /viewers") {
                (
                    "200 OK",
                    serde_json::json!({ "ok": true, "count": viewers }).to_string(),
                    false,
                )
            } else if line.starts_with("POST /open ") {
                if accept_open {
                    ("200 OK", r#"{"ok":true}"#.to_owned(), false)
                } else {
                    (
                        "400 Bad Request",
                        r#"{"ok":false,"error":"not a markdown file"}"#.to_owned(),
                        false,
                    )
                }
            } else if line.starts_with("POST /ticket ") {
                (
                    "200 OK",
                    serde_json::json!({ "ok": true, "ticket": "b".repeat(64) }).to_string(),
                    false,
                )
            } else if line.starts_with("POST /shutdown ") {
                ("200 OK", r#"{"ok":true}"#.to_owned(), true)
            } else {
                ("404 Not Found", "not found".to_owned(), false)
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
            if stop {
                break;
            }
        }
    });
    requests
}

#[test]
fn browser_preview_mints_ticket_only_when_opening_a_new_tab() {
    // 1. No opener: refuses before touching the server at all.
    {
        let (mut env, listener) = Env::with_listener();
        env.system_path = "";
        env.bin = stand_ins().join("none");
        let requests = mock_blueline(&env, listener, 0, true);
        let file = env.markdown("a.md");
        let err = env.fails(&[file.to_str().unwrap()]);
        assert!(
            err.contains("neither open nor xdg-open is on PATH"),
            "{err}"
        );
        let seen: Vec<String> = requests.try_iter().map(|(l, _)| l).collect();
        assert!(seen.is_empty(), "{seen:?}");
    }

    // 2. /open rejects the file: never mints a ticket.
    {
        let (env, listener) = Env::with_listener();
        let requests = mock_blueline(&env, listener, 0, false);
        let text = env.path("notes.txt");
        fs::write(&text, "plain").unwrap();
        let err = env.fails(&["--browser", text.to_str().unwrap()]);
        assert!(err.contains("would not take"), "{err}");
        let seen: Vec<String> = requests.try_iter().map(|(l, _)| l).collect();
        assert!(
            seen.iter().any(|r| r.starts_with("POST /open ")),
            "{seen:?}"
        );
        assert!(
            !seen.iter().any(|r| r.starts_with("POST /ticket ")),
            "{seen:?}"
        );
        assert!(env.opened().is_empty());
    }

    // 3. File already open in a browser tab: reloads via /open and never mints a ticket.
    {
        let (env, listener) = Env::with_listener();
        let requests = mock_blueline(&env, listener, 1, true);
        let file = env.markdown("a.md");
        let out = env.ok(&[file.to_str().unwrap()]);
        assert!(out.contains("already open in a browser tab"), "{out}");
        let seen: Vec<String> = requests.try_iter().map(|(l, _)| l).collect();
        assert!(
            seen.iter().any(|r| r.starts_with("POST /open ")),
            "{seen:?}"
        );
        assert!(
            !seen.iter().any(|r| r.starts_with("POST /ticket ")),
            "{seen:?}"
        );
        assert!(env.opened().is_empty());
    }

    // 4. Opening a new tab: registers via /open before minting /ticket.
    {
        let (env, listener) = Env::with_listener();
        let requests = mock_blueline(&env, listener, 0, true);
        let file = env.markdown("a.md");
        env.ok(&[file.to_str().unwrap()]);
        let seen: Vec<String> = requests.try_iter().map(|(l, _)| l).collect();
        let open_at = seen
            .iter()
            .position(|r| r.starts_with("POST /open "))
            .unwrap();
        let ticket_at = seen
            .iter()
            .position(|r| r.starts_with("POST /ticket "))
            .unwrap();
        assert!(open_at < ticket_at, "{seen:?}");
        assert_eq!(env.opened(), vec![env.url(&file, "tab")]);
    }
}

#[test]
fn term_reuse_suppresses_competing_reload_and_waits_for_navigation() {
    // 1. Reusing a pane suppresses /open reload only when the reused tab is on
    //    a channel /open would broadcast to (same file or bare `/`). Opening a
    //    fresh pane or switching to a different file keeps reload: true so bare
    //    `/` tabs and other tabs on the target file still update.
    {
        let (env, listener) = Env::with_listener_in(true);
        let requests = mock_blueline(&env, listener, 0, true);
        let a = env.markdown("a.md");
        let b = env.markdown("b.md");

        env.ok(&["--term", a.to_str().unwrap()]);
        env.ok(&["--term", a.to_str().unwrap()]);
        env.ok(&["--term", b.to_str().unwrap()]);

        // A reused tab currently on bare `/` also suppresses /open reload.
        let bare = format!("t1 p10\n1 http://127.0.0.1:{}/\n", env.port);
        fs::write(env.path("browsers/kp10"), bare).unwrap();
        env.ok(&["--term", a.to_str().unwrap()]);

        let opens: Vec<serde_json::Value> = requests
            .try_iter()
            .filter(|(line, _)| line.starts_with("POST /open "))
            .map(|(_, body)| serde_json::from_str(&body).unwrap())
            .collect();
        assert_eq!(opens.len(), 4, "{opens:?}");
        assert_eq!(opens[0]["reload"], true, "{opens:?}");
        assert_eq!(opens[0]["reload_current"], true, "{opens:?}");
        assert_eq!(opens[1]["reload"], false, "{opens:?}");
        assert_eq!(opens[1]["reload_current"], true, "{opens:?}");
        assert_eq!(opens[2]["reload"], true, "{opens:?}");
        assert_eq!(opens[2]["reload_current"], true, "{opens:?}");
        assert_eq!(opens[3]["reload"], true, "{opens:?}");
        assert_eq!(opens[3]["reload_current"], false, "{opens:?}");
    }

    // 2. navigate() waits for the new document to finish loading for both
    //    cross-file (a -> b) and same-file (b -> b) reuse.
    {
        let env = Env::new(true);
        let a = env.markdown("a.md");
        let b = env.markdown("b.md");
        env.ok(&["--term", a.to_str().unwrap()]);

        for (label, target, json_mode) in [
            ("cross-file", &b, false),
            ("same-file", &b, false),
            ("json-output", &a, true),
        ] {
            let mut cmd = env.command(&["--term", target.to_str().unwrap()]);
            cmd.env("FAKE_NAVIGATE_POLLS", "3");
            if json_mode {
                cmd.env("AGENT_BROWSER_JSON", "1");
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{label} blueline --term failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                env.browsers(),
                vec![(
                    "kp10".into(),
                    format!("t1 p10\n1 {}\n", env.url(target, "pane"))
                )],
                "{label}"
            );
            assert!(!env.path("browsers/kp10.pending").exists(), "{label}");
            assert!(!env.path("browsers/kp10.wait").exists(), "{label}");
        }
    }
}

#[test]
fn term_opens_navigates_resets_and_stops_a_pane_preview() {
    let env = Env::new(true);
    let a = env.markdown("a.md");
    let b = env.markdown("b.md");

    let out = env.ok(&["--term", a.to_str().unwrap()]);
    assert_eq!(
        out,
        format!("blueline: previewing {} in a new pane\n", a.display())
    );
    assert_eq!(
        env.browsers(),
        vec![(
            "kp10".into(),
            format!("t1 p10\n1 {}\n", env.url(&a, "pane"))
        )]
    );

    // A second file navigates the same preview.
    let out = env.ok(&["--term", b.to_str().unwrap()]);
    assert_eq!(out, format!("blueline: previewing {}\n", b.display()));
    assert_eq!(
        env.browsers(),
        vec![(
            "kp10".into(),
            format!("t1 p10\n1 {}\n", env.url(&b, "pane"))
        )]
    );

    assert_eq!(env.ok(&["--pane"]), "p10\n");
    assert_eq!(env.ok(&["--", "snapshot", "-i"]), "ACTION snapshot -i\n");

    // --reset replaces the pane, on the file it was showing.
    let out = env.ok(&["--reset"]);
    assert_eq!(
        out,
        format!(
            "blueline: reset ok - previewing {} in a new pane\n",
            b.display()
        )
    );
    assert_eq!(env.browsers().len(), 1);
    assert_eq!(env.browsers()[0].0, "kp11");

    let out = env.ok(&["--stop"]);
    assert_eq!(
        out,
        format!(
            "blueline: stopped the server on {} and closed this tab's preview\n",
            env.port
        )
    );
    assert!(env.browsers().is_empty());
}

#[test]
fn a_browser_with_tabs_of_its_own_keeps_them() {
    let env = Env::new(true);
    fs::create_dir_all(env.path("browsers")).unwrap();
    fs::write(env.path("browsers/mine"), "t1 p5\n1 https://example.com/\n").unwrap();
    let a = env.markdown("a.md");

    let out = env.ok(&["--term", a.to_str().unwrap()]);
    assert_eq!(
        out,
        format!(
            "blueline: previewing {} in a new tab of this tab's browser\n",
            a.display()
        )
    );
    assert_eq!(env.ok(&["--pane"]), "p5\n");

    env.ok(&["--stop"]);
    assert_eq!(
        env.browsers(),
        vec![("mine".into(), "t1 p5\n1 https://example.com/\n".into())]
    );
}

#[test]
fn pane_modes_need_a_preview() {
    let env = Env::new(true);
    let err = env.fails(&["--pane"]);
    assert!(err.contains("no preview in this tab"), "{err}");
    let err = env.fails(&["--", "snapshot"]);
    assert!(err.contains("no preview in this tab"), "{err}");
    let err = env.fails(&["--reset"]);
    assert!(
        err.contains("no pane preview in this tab to reset"),
        "{err}"
    );
}

/// A process that took the port first and replies to `/health` with the given
/// HTTP status and body, refusing every other route. Records the request line
/// of every request it gets.
fn fake_server(
    listener: TcpListener,
    health_status: &'static str,
    health_body: String,
) -> std::sync::mpsc::Receiver<String> {
    use std::io::{BufRead, BufReader, Write};
    let (seen, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut first = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut first).unwrap_or_default();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let _ = seen.send(first.trim().to_owned());
            let reply = if first.starts_with("GET /health") {
                format!(
                    "HTTP/1.1 {health_status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{health_body}",
                    health_body.len()
                )
            } else {
                "HTTP/1.1 500 Nope\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    requests
}

/// A process that took the port first and says it is blueline, as issue #33
/// describes: its /health names a pid of someone else's, and it refuses
/// /shutdown. Records the paths of every request it gets.
fn impostor(listener: TcpListener, health: String) -> std::sync::mpsc::Receiver<String> {
    fake_server(listener, "200 OK", health)
}

#[test]
fn an_impostor_on_the_port_gets_no_signal_and_no_paths() {
    let (env, listener) = Env::with_listener();
    let mut victim = Command::new("sleep").arg("30").spawn().unwrap();
    let health = serde_json::json!({
        "ok": true, "server": "blueline", "version": "9.9.9",
        "pid": victim.id(), "exe": "/nope", "proof": "00",
    })
    .to_string();
    let requests = impostor(listener, health);

    let err = env.fails(&["--stop"]);
    assert!(err.contains("would not stop"), "{err}");
    let file = env.markdown("secret plans.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("would not stop"), "{err}");

    assert!(
        victim.try_wait().unwrap().is_none(),
        "the pid the impostor named was signalled"
    );
    let _ = victim.kill();
    let _ = victim.wait();
    let seen: Vec<String> = requests.try_iter().collect();
    assert!(
        seen.iter()
            .all(|r| r.starts_with("GET /health ") || r.starts_with("POST /shutdown ")),
        "{seen:?}"
    );
    assert!(env.opened().is_empty());
}

#[test]
fn something_that_is_not_blueline_is_sent_nothing() {
    let (env, listener) = Env::with_listener();
    let requests = impostor(listener, "<html>hello</html>".to_owned());
    let file = env.markdown("a.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("does not say it is blueline"), "{err}");
    let seen: Vec<String> = requests.try_iter().collect();
    assert!(
        seen.iter().all(|r| r.starts_with("GET /health ")),
        "{seen:?}"
    );
    assert!(env.opened().is_empty());
}

#[test]
fn foreign_server_returning_404_on_health_is_refused_and_not_stopped() {
    let (env, listener) = Env::with_listener();
    let requests = fake_server(listener, "404 Not Found", "not found".to_owned());
    let file = env.markdown("a.md");

    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("does not say it is blueline"), "{err}");

    let err = env.fails(&["--stop"]);
    assert!(err.contains("does not say it is blueline"), "{err}");
    assert!(err.contains("not stopping it"), "{err}");

    let seen: Vec<String> = requests.try_iter().collect();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen.iter().all(|r| r.starts_with("GET /health ")),
        "{seen:?}"
    );
    assert!(env.opened().is_empty());
}

#[test]
fn stop_leaves_terminal_browser_tabs_alone_when_port_is_not_blueline() {
    // Foreign server (Holder::Unknown) on the port: its tab must stay open.
    {
        let (env, listener) = Env::with_listener_in(true);
        let _requests = fake_server(listener, "404 Not Found", "not found".to_owned());
        fs::create_dir_all(env.path("browsers")).unwrap();
        let tab_state = format!("t1 p5\n1 http://127.0.0.1:{}/\n", env.port);
        fs::write(env.path("browsers/dev"), &tab_state).unwrap();

        let err = env.fails(&["--stop"]);
        assert!(err.contains("does not say it is blueline"), "{err}");
        assert!(err.contains("not stopping it"), "{err}");
        assert_eq!(env.browsers(), vec![("dev".into(), tab_state)]);
    }

    // Unverified impostor refusing /shutdown: tabs must also stay open.
    {
        let (env, listener) = Env::with_listener_in(true);
        let health = serde_json::json!({
            "ok": true, "server": "blueline", "version": "9.9.9",
            "exe": "/nope", "proof": "00",
        })
        .to_string();
        let _requests = impostor(listener, health);
        fs::create_dir_all(env.path("browsers")).unwrap();
        let tab_state = format!("t1 p5\n1 http://127.0.0.1:{}/\n", env.port);
        fs::write(env.path("browsers/dev"), &tab_state).unwrap();

        let err = env.fails(&["--stop"]);
        assert!(err.contains("would not stop"), "{err}");
        assert_eq!(env.browsers(), vec![("dev".into(), tab_state)]);
    }

    // No server on the port (Holder::Nobody): a stale preview tab is still closed.
    {
        let env = Env::new(true);
        fs::create_dir_all(env.path("browsers")).unwrap();
        let tab_state = format!(
            "t1 p5\n1 http://127.0.0.1:{}/?file=%2Fa.md&surface=pane\n",
            env.port
        );
        fs::write(env.path("browsers/stale"), &tab_state).unwrap();

        let out = env.ok(&["--stop"]);
        assert_eq!(
            out,
            format!(
                "blueline: no server on {} and closed this tab's preview\n",
                env.port
            )
        );
        assert!(env.browsers().is_empty());
    }
}

#[test]
fn non_http_service_on_port_is_refused_and_not_stopped() {
    use std::io::Write;

    let (env, listener) = Env::with_listener();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.write_all(b"-ERR unknown command\r\n");
        }
    });

    let file = env.markdown("a.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("does not say it is blueline"), "{err}");

    let err = env.fails(&["--stop"]);
    assert!(err.contains("does not say it is blueline"), "{err}");
    assert!(err.contains("not stopping it"), "{err}");
    assert!(env.opened().is_empty());
}

#[test]
fn stalled_service_on_port_is_refused_and_not_stopped() {
    let (env, listener) = Env::with_listener();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut held = Vec::new();
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            held.push(stream);
        }
        let _ = done_rx.recv();
        drop(held);
    });

    let file = env.markdown("a.md");
    let err = env.fails(&[file.to_str().unwrap()]);
    assert!(err.contains("does not say it is blueline"), "{err}");

    let err = env.fails(&["--stop"]);
    assert!(err.contains("does not say it is blueline"), "{err}");
    assert!(err.contains("not stopping it"), "{err}");
    assert!(env.opened().is_empty());

    let _ = done_tx.send(());
    handle.join().unwrap();
}
