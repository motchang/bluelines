//! Integration tests for the render server: each test starts `blueline serve`
//! on a free port and talks to it over plain HTTP, with the token from the
//! token file and the view key a ticket gets, the way the CLI and a browser do.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait for a reload that should come. File events can take a
/// moment on macOS.
const RELOAD_WAIT: Duration = Duration::from_secs(10);
/// How long to watch for a reload that should not come.
const QUIET_WAIT: Duration = Duration::from_millis(1500);

struct Server {
    child: Child,
    port: u16,
    /// The server's XDG_RUNTIME_DIR, which its token file goes under.
    state: tempfile::TempDir,
    token: String,
    /// The view key a redeemed ticket gave.
    key: String,
}

impl Server {
    fn start() -> Self {
        let state = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_blueline"))
            .args(["serve", "--port", "0"])
            .env_remove("BLUELINE_PORT")
            .env("XDG_RUNTIME_DIR", state.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start the server");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("read the listening line");
        let port = line
            .trim()
            .rsplit(':')
            .next()
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("unexpected first line: {line:?}"));
        let mut server = Server {
            child,
            port,
            state,
            token: String::new(),
            key: String::new(),
        };
        server.token = std::fs::read_to_string(server.token_path()).expect("a token file");
        let ticket = server.ticket();
        let redeemed = server.anonymous("GET", &format!("/?ticket={ticket}"), &[], None);
        assert_eq!(redeemed.status, 303);
        server.key = redeemed
            .header("location")
            .and_then(|l| l.strip_prefix("/?key="))
            .expect("a key")
            .to_owned();
        server
    }

    /// The token file, in the one `blueline-<uid>` directory under XDG_RUNTIME_DIR.
    fn token_path(&self) -> PathBuf {
        let dir = std::fs::read_dir(self.state.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("blueline-")
            })
            .expect("a state directory");
        dir.join(format!("server-{}.token", self.port))
    }

    fn ticket(&self) -> String {
        let reply = self.request("POST", "/ticket", &[], None);
        reply.json()["ticket"].as_str().unwrap().to_owned()
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn get(&self, target: &str) -> Reply {
        self.request("GET", target, &[], None)
    }

    fn open(&self, path: &Path, current: Option<bool>) -> Reply {
        let mut body = serde_json::json!({ "path": path });
        if let Some(current) = current {
            body["current"] = current.into();
        }
        self.request(
            "POST",
            "/open",
            &[("content-type", "application/json")],
            Some(&body.to_string()),
        )
    }

    /// `target` with the view key added to its query.
    fn keyed(&self, target: &str) -> String {
        let sep = if target.contains('?') { '&' } else { '?' };
        format!("{target}{sep}key={}", self.key)
    }

    /// A request with the token and the view key, as the CLI and a browser it
    /// handed a page to would send.
    fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Reply {
        let bearer = format!("Bearer {}", self.token);
        let mut all = vec![("authorization", bearer.as_str())];
        all.extend_from_slice(headers);
        self.anonymous(method, &self.keyed(target), &all, body)
    }

    /// A request with neither, as any other local process could send.
    fn anonymous(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Reply {
        let host = self.host();
        let mut all = vec![("host", host.as_str())];
        all.extend_from_slice(headers);
        request(self.port, method, target, &all, body)
    }

    /// Opens a reload stream and waits until the server has answered it, so the
    /// page is counted by the time this returns.
    fn events(&self, target: &str) -> Events {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        write!(
            stream,
            "GET {} HTTP/1.1\r\nhost: {}\r\naccept: text/event-stream\r\n\r\n",
            self.keyed(target),
            self.host()
        )
        .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        Events {
            status: status.split_whitespace().nth(1).unwrap().parse().unwrap(),
            stream,
            lines: received,
        }
    }
}

impl Drop for Server {
    /// Asks the server to exit rather than killing it, so that a coverage run
    /// gets to write the server's profile on the way out. Killed only if it
    /// does not go.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = std::panic::catch_unwind(|| self.request("POST", "/shutdown", &[], None));
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|_| panic!("not JSON ({}): {}", self.status, self.body))
    }
}

fn request(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nconnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let body = body.unwrap_or("");
    head.push_str(&format!("content-length: {}\r\n\r\n{body}", body.len()));
    stream.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").expect("a complete reply");
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_owned(),
    }
}

struct Events {
    status: u16,
    stream: TcpStream,
    lines: mpsc::Receiver<String>,
}

impl Events {
    /// Whether a reload arrives within `wait`.
    fn reloaded(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line == "data: reload" => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    }

    fn close(self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn query(path: &Path) -> String {
    form_urlencoded::byte_serialize(path.to_string_lossy().as_bytes()).collect()
}

/// A temporary directory with its symlinks resolved, so the paths the server
/// reports compare equal to the ones the test built.
fn workdir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

fn write(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
}

/// Gives a just-connected stream's directory watch time to arm.
fn settle() {
    thread::sleep(Duration::from_millis(300));
}

#[test]
fn health_reports_the_server_and_its_files() {
    let server = Server::start();
    let health = server.get("/health").json();
    assert_eq!(health["ok"], true);
    assert_eq!(health["server"], "blueline");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["pid"].is_null(), "a pid is not something to act on");
    assert!(health["exe"].is_string());
    assert!(health["file"].is_null());
    assert!(health["recent"].is_null());

    let (_dir, root) = workdir();
    let pane = root.join("pane.md");
    let tab = root.join("tab.md");
    write(&pane, "pane");
    write(&tab, "tab");
    assert_eq!(server.open(&pane, None).status, 200);
    assert_eq!(server.open(&tab, Some(false)).status, 200);
    let health = server.get("/health").json();
    assert_eq!(health["file"], pane.to_str().unwrap());
    assert_eq!(health["recent"], tab.to_str().unwrap());

    // The paths are the user's, and only the token gets them.
    let health = server.anonymous("GET", "/health", &[], None).json();
    assert_eq!(health["server"], "blueline");
    assert!(health.get("file").is_none());
    assert!(health.get("recent").is_none());
}

#[test]
fn health_proves_it_knows_the_token() {
    use hmac::{Hmac, KeyInit, Mac};
    let server = Server::start();
    let challenge = "0123abcd";
    let health = server
        .anonymous(
            "GET",
            "/health",
            &[("x-blueline-challenge", challenge)],
            None,
        )
        .json();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(server.token.as_bytes()).unwrap();
    mac.update(b"blueline health v1\n");
    mac.update(challenge.as_bytes());
    let expected: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(health["proof"], expected);

    let health = server.anonymous("GET", "/health", &[], None).json();
    assert!(health.get("proof").is_none());
}

#[test]
fn the_token_file_is_private_and_goes_with_the_server() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    let path = server.token_path();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert_eq!(server.token.len(), 64);
    drop(server);
    assert!(!path.exists(), "a stopped server leaves no token behind");
}

#[test]
fn the_token_file_outlives_the_listener_on_shutdown() {
    let mut server = Server::start();
    let path = server.token_path();
    assert!(server.get("/health").json().get("stopping").is_none());
    assert_eq!(server.request("POST", "/shutdown", &[], None).status, 200);
    // Whenever the token file is found gone, the port must already be closed:
    // a server still answering without its token reads as an impostor.
    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(server.child.try_wait(), Ok(None)) && Instant::now() < deadline {
        if !path.exists() {
            assert!(
                TcpStream::connect(("127.0.0.1", server.port)).is_err(),
                "the server still listens after removing its token file"
            );
        }
        thread::sleep(Duration::from_millis(1));
    }
    let status = server.child.wait().unwrap();
    assert!(status.success(), "{status:?}");
    assert!(!path.exists(), "a stopped server leaves no token behind");
}

#[test]
fn health_says_when_the_server_is_stopping() {
    let server = Server::start();
    // A connection made before the shutdown, so that its request is answered
    // whenever it is sent, even after the listener has closed.
    let mut early = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    assert_eq!(server.request("POST", "/shutdown", &[], None).status, 200);
    write!(
        early,
        "GET /health HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n\r\n",
        server.host()
    )
    .unwrap();
    let mut reply = String::new();
    early.read_to_string(&mut reply).unwrap();
    assert!(reply.contains(r#""stopping":true"#), "{reply}");
}

#[test]
fn a_termination_signal_removes_the_token_file() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let mut server = Server::start();
        let path = server.token_path();
        let pid = libc::pid_t::try_from(server.child.id()).unwrap();
        // SAFETY: kill only sends a signal to the child this test started.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let status = server.child.wait().unwrap();
        assert!(status.success(), "signal {signal}: {status:?}");
        assert!(!path.exists(), "signal {signal} left the token behind");
    }
}

#[test]
fn other_local_processes_get_nothing() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    write(&doc, "# private");
    let open = serde_json::json!({ "path": doc }).to_string();

    // No token, or the wrong one: the tooling routes refuse outright.
    for headers in [vec![], vec![("authorization", "Bearer 00")]] {
        for (method, target, body) in [
            ("POST", "/open", Some(open.as_str())),
            ("POST", "/shutdown", None),
            ("POST", "/ticket", None),
            ("GET", "/viewers", None),
        ] {
            let reply = server.anonymous(method, target, &headers, body);
            assert_eq!(reply.status, 401, "{target} with {headers:?}");
        }
    }

    // No view key: not even a registered file is shown.
    assert_eq!(server.open(&doc, Some(false)).status, 200);
    for target in [
        format!("/?file={}", query(&doc)),
        format!("/events?file={}", query(&doc)),
        format!("/image?file={}", query(&doc)),
        "/".to_owned(),
    ] {
        let reply = server.anonymous("GET", &target, &[], None);
        assert_eq!(reply.status, 403, "{target}");
        assert!(!reply.body.contains("private"), "{target}");
    }
    let reply = server.anonymous("GET", "/?key=00", &[], None);
    assert_eq!(reply.status, 403);
    let reply = server.anonymous("GET", "/?key=", &[], None);
    assert_eq!(reply.status, 403);
    // The assets hold nothing of the user's.
    let reply = server.anonymous("GET", "/assets/highlight.js", &[], None);
    assert_eq!(reply.status, 200);
}

#[test]
fn a_ticket_is_good_once() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("a b.md");
    write(&doc, "# doc");
    server.open(&doc, Some(false));

    let ticket = server.ticket();
    let target = format!("/?file={}&surface=pane&ticket={ticket}", query(&doc));
    let first = server.anonymous("GET", &target, &[], None);
    assert_eq!(first.status, 303);
    // The key takes the ticket's place, and nothing is left in a cookie for
    // the browser to hand to other servers on 127.0.0.1.
    assert_eq!(
        first.header("location"),
        Some(format!("/?file={}&surface=pane&key={}", query(&doc), server.key).as_str())
    );
    assert!(first.header("set-cookie").is_none());
    assert_eq!(first.header("referrer-policy"), Some("no-referrer"));
    let page = server.anonymous("GET", first.header("location").unwrap(), &[], None);
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<title>a b.md</title>"));
    // The page's URL holds the key, and nothing on it may pass that on.
    assert_eq!(page.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(page.header("cache-control"), Some("no-store"));
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));

    // Spent: it gets nothing a second time.
    let again = server.anonymous("GET", &target, &[], None);
    assert_eq!(again.status, 403);
    assert!(again.header("location").is_none());

    let reply = server.anonymous("GET", "/?ticket=nope", &[], None);
    assert_eq!(reply.status, 403);
}

#[test]
fn foreign_hosts_are_refused() {
    let server = Server::start();
    for host in [
        "evil.example:80",
        "127.0.0.1",
        "localhost:1",
        &format!("evil.example:{}", server.port),
    ] {
        let reply = request(server.port, "GET", "/health", &[("host", host)], None);
        assert_eq!(reply.status, 403, "{host}");
    }
    for host in [
        format!("localhost:{}", server.port),
        format!("LOCALHOST:{}", server.port),
        format!("LocalHost:{}", server.port),
    ] {
        let reply = request(server.port, "GET", "/health", &[("host", &host)], None);
        assert_eq!(reply.status, 200, "{host}");
    }
}

#[test]
fn open_validates_its_input() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    let text = root.join("doc.txt");
    write(&doc, "# doc");
    write(&text, "text");

    let reply = server.request(
        "POST",
        "/open",
        &[("origin", "https://evil.example")],
        Some(&serde_json::json!({ "path": doc }).to_string()),
    );
    assert_eq!(reply.status, 403);

    let reply = server.request("POST", "/open", &[], Some("{}"));
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["error"], "missing path");

    let reply = server.open(&text, None);
    assert_eq!(reply.status, 400);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("not a markdown file")
    );

    let reply = server.open(&root.join("missing.md"), None);
    assert_eq!(reply.status, 400);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("no such file")
    );

    let reply = server.open(&root.join("sub/../doc.md"), None);
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json(), serde_json::json!({ "ok": true, "file": doc }));

    // GET is not how /open is used.
    assert_eq!(server.get("/open").status, 404);
}

#[test]
fn only_registered_paths_are_served() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    let secret = root.join("secret.md");
    write(&doc, "hello *world*");
    write(&secret, "secret");

    for target in [
        format!("/?file={}", query(&secret)),
        format!("/?file={}", query(&root.join("nope.md"))),
        format!("/events?file={}", query(&secret)),
        format!("/image?file={}", query(&secret)),
        "/image".to_owned(),
        "/elsewhere".to_owned(),
        "/assets/nope.js".to_owned(),
    ] {
        let reply = server.get(&target);
        assert_eq!(reply.status, 404, "{target}");
        assert_eq!(reply.body, "not found", "{target}");
    }
    let viewers = server.get(&format!("/viewers?file={}", query(&secret)));
    assert_eq!(
        viewers.json(),
        serde_json::json!({ "ok": true, "count": 0 })
    );

    assert_eq!(server.open(&doc, Some(false)).status, 200);
    let page = server.get(&format!("/?file={}", query(&doc)));
    assert_eq!(page.status, 200);
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(page.header("cache-control"), Some("no-store"));
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert!(page.body.contains("<title>doc.md</title>"));
    assert!(page.body.contains("hello <em>world</em>"));
    assert!(page.body.contains(&format!(
        "\"/events?file={}&surface=tab&key={}\"",
        query(&doc),
        server.key
    )));
}

#[test]
fn relative_links_and_images_are_served_through_the_document() {
    let server = Server::start();
    let (_dir, root) = workdir();
    std::fs::create_dir(root.join("sub")).unwrap();
    let doc = root.join("doc.md");
    let linked = root.join("sub/linked doc.md");
    let picture = root.join("sub/pic.svg");
    let unlinked = root.join("sub/unlinked.md");
    write(
        &doc,
        "# Title\n\n## Part\n\n[next](sub/linked%20doc.md#intro) \
         ![pic](sub/pic.svg) [web](https://example.com/x.md)\n",
    );
    write(&linked, "# intro");
    write(&picture, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    write(&unlinked, "nope");
    server.open(&doc, Some(false));

    // Nothing the document points at is served before it has been rendered.
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&picture)))
            .status,
        404
    );

    let page = server.get(&format!("/?file={}&surface=pane", query(&doc)));
    assert!(page.body.contains(&format!(
        "href=\"/?file={}&amp;surface=pane&amp;key={}#intro\"",
        query(&linked),
        server.key
    )));
    assert!(page.body.contains(&format!(
        "src=\"/image?file={}&amp;key={}\"",
        query(&picture),
        server.key
    )));
    assert!(page.body.contains("href=\"https://example.com/x.md\""));
    assert!(
        page.body
            .contains(r##"<li class="toc-l2"><a href="#part">Part</a></li>"##)
    );

    let linked_page = server.get(&format!("/?file={}", query(&linked)));
    assert_eq!(linked_page.status, 200);
    let image = server.get(&format!("/image?file={}", query(&picture)));
    assert_eq!(image.status, 200);
    assert_eq!(image.header("content-type"), Some("image/svg+xml"));
    assert_eq!(image.header("cache-control"), Some("no-store"));
    assert_eq!(image.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        image.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    // An image is not a page, and a page is not an image.
    assert_eq!(
        server.get(&format!("/?file={}", query(&picture))).status,
        404
    );
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&linked)))
            .status,
        404
    );
    assert_eq!(
        server.get(&format!("/?file={}", query(&unlinked))).status,
        404
    );
}

#[test]
fn links_cannot_reach_files_outside_the_link_root() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let repo = top.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    let doc = repo.join("docs/doc.md");
    let readme = repo.join("README.md");
    let secret = top.join("secret.md");
    let picture = top.join("pic.png");
    write(
        &doc,
        &format!(
            "[up](../README.md) [abs]({}) [out](../../secret.md) \
             [rooted](/../secret.md) ![pic](/../pic.png)\n",
            secret.display()
        ),
    );
    write(&readme, "# readme");
    write(&secret, "secret");
    write(&picture, "png");
    server.open(&doc, Some(false));

    let page = server.get(&format!("/?file={}", query(&doc)));
    assert!(
        page.body
            .contains(&format!("href=\"/?file={}", query(&readme)))
    );
    assert!(!page.body.contains(&query(&secret)));
    assert!(!page.body.contains(&query(&picture)));
    assert_eq!(
        server.get(&format!("/?file={}", query(&readme))).status,
        200
    );
    assert_eq!(
        server.get(&format!("/?file={}", query(&secret))).status,
        404
    );
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&picture)))
            .status,
        404
    );
}

#[test]
fn a_linked_document_keeps_the_root_it_was_reached_under() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let notes = top.join("notes");
    std::fs::create_dir_all(notes.join("sub")).unwrap();
    let index = notes.join("index.md");
    let page = notes.join("sub/page.md");
    let secret = top.join("secret.md");
    write(&index, "[page](sub/page.md)");
    write(&page, "[back](../index.md) [out](../../secret.md)");
    write(&secret, "secret");
    server.open(&index, Some(false));
    server.get(&format!("/?file={}", query(&index)));

    // Outside a git work tree the root is the opened file's directory, so the
    // linked page can link back up to it but no further.
    let body = server.get(&format!("/?file={}", query(&page))).body;
    assert!(body.contains(&format!("href=\"/?file={}", query(&index))));
    assert!(!body.contains(&query(&secret)));
    assert_eq!(
        server.get(&format!("/?file={}", query(&secret))).status,
        404
    );
}

#[test]
fn a_link_does_not_widen_the_root_of_a_file_opened_before() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let notes = top.join("notes");
    std::fs::create_dir_all(notes.join("sub")).unwrap();
    let index = notes.join("index.md");
    let page = notes.join("sub/page.md");
    let other = notes.join("other.md");
    write(&index, "[page](sub/page.md)");
    write(&page, "[other](../other.md)");
    write(&other, "other");
    // Opened on its own first, the page's root is its own directory.
    server.open(&page, Some(false));
    server.open(&index, Some(false));
    server.get(&format!("/?file={}", query(&index)));

    let body = server.get(&format!("/?file={}", query(&page))).body;
    assert!(!body.contains(&query(&other)));
    assert_eq!(server.get(&format!("/?file={}", query(&other))).status, 404);
}

#[test]
fn a_linked_file_repointed_outside_the_root_is_not_served() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let repo = top.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let doc = repo.join("doc.md");
    let linked = repo.join("linked.md");
    let picture = repo.join("pic.png");
    let secret = top.join("secret.md");
    let private = top.join("private.png");
    write(&doc, "[linked](linked.md) ![pic](pic.png)");
    write(&linked, "linked");
    write(&picture, "png");
    write(&secret, "secret");
    write(&private, "private");
    server.open(&doc, Some(false));
    server.get(&format!("/?file={}", query(&doc)));
    assert_eq!(
        server.get(&format!("/?file={}", query(&linked))).status,
        200
    );
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&picture)))
            .status,
        200
    );

    std::fs::remove_file(&linked).unwrap();
    std::fs::remove_file(&picture).unwrap();
    std::os::unix::fs::symlink(&secret, &linked).unwrap();
    std::os::unix::fs::symlink(&private, &picture).unwrap();
    assert_eq!(
        server.get(&format!("/?file={}", query(&linked))).status,
        404
    );
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&picture)))
            .status,
        404
    );
}

#[test]
fn raw_html_images_follow_the_same_rules_as_markdown_images() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let repo = top.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("docs/assets")).unwrap();
    let doc = repo.join("docs/doc.md");
    let demo = repo.join("docs/assets/demo.png");
    let logo = repo.join("docs/assets/logo.svg");
    let ampersand = repo.join("docs/assets/a&b.png");
    let commented = repo.join("docs/assets/commented.png");
    let secret = top.join("secret.png");
    write(&demo, "png");
    write(&logo, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    write(&ampersand, "png");
    write(&commented, "png");
    write(&secret, "secret");
    write(
        &doc,
        "<p align=\"center\">\n  <img src=\"./assets/demo.png\" width=\"600\">\n</p>\n\n\
         Inline <img src='assets/logo.svg?raw=true#view'> and \
         <img src=\"/docs/assets/a&amp;b.png\"> and \
         <img src=\"https://example.com/badge.svg\">.\n\n\
         <img src=\"../../secret.png\">\n\n\
         <img src=\"/../secret.png\">\n\n\
         <img src=\"&#x2e;&#x2e;/&#x2e;&#x2e;/secret.png\">\n\n\
         <img src=\"./doc.md\">\n\n\
         <!-- <img src=\"./assets/commented.png\"> -->\n\n\
         <div>\n<img src=\"https://evil.example/leak.png\" alt=\"\n\n\
         <img src='./assets/demo.png# &#114;eferrerpolicy=unsafe-url x'>\n\n\
         <img src='./assets/demo.png#/&#114;eferrerpolicy=unsafe-url'>\n",
    );
    server.open(&doc, Some(false));

    let page = server.get(&format!("/?file={}", query(&doc)));
    assert_eq!(page.status, 200);
    assert!(page.body.contains(&format!(
        "src=\"/image?file={}&amp;key={}\" width=\"600\"",
        query(&demo),
        server.key
    )));
    assert!(page.body.contains(&format!(
        "src=\"/image?file={}&amp;key={}#view\"",
        query(&logo),
        server.key
    )));
    assert!(page.body.contains(&format!(
        "src=\"/image?file={}&amp;key={}\"",
        query(&ampersand),
        server.key
    )));
    assert!(page.body.contains("src=\"https://example.com/badge.svg\""));
    assert!(!page.body.contains(&query(&secret)));
    assert!(!page.body.contains(&query(&commented)));
    assert!(!page.body.contains(&format!("/image?file={}", query(&doc))));
    // Fragment delimiters must be percent-encoded so an entity-encoded
    // fragment cannot smuggle a referrerpolicy attribute across HTML blocks.
    assert!(page.body.contains("#%20referrerpolicy=unsafe-url%20x\""));
    assert!(page.body.contains("#%2Freferrerpolicy=unsafe-url\""));
    assert!(!page.body.contains(" referrerpolicy=unsafe-url"));
    assert!(!page.body.contains("/referrerpolicy=unsafe-url"));

    for allowed in [&demo, &logo, &ampersand] {
        assert_eq!(
            server
                .get(&format!("/image?file={}", query(allowed)))
                .status,
            200,
            "{}",
            allowed.display()
        );
    }
    for denied in [&secret, &commented, &doc] {
        assert_eq!(
            server.get(&format!("/image?file={}", query(denied))).status,
            404,
            "{}",
            denied.display()
        );
    }

    // Repointing a registered raw HTML image outside the link root must 404.
    std::fs::remove_file(&demo).unwrap();
    std::os::unix::fs::symlink(&secret, &demo).unwrap();
    assert_eq!(
        server.get(&format!("/image?file={}", query(&demo))).status,
        404
    );
}

#[cfg(unix)]
#[test]
fn symlinked_directory_links_match_canonical_cli_paths() {
    let server = Server::start();
    let (_dir, top) = workdir();
    let repo = top.join("repo");
    let real_dir = repo.join("real");
    let outside = top.join("outside");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let sym_dir = repo.join("sym");
    let escape = repo.join("escape");
    std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
    std::os::unix::fs::symlink(&outside, &escape).unwrap();

    let a = repo.join("a.md");
    let b = real_dir.join("b.md");
    let b_via_sym = sym_dir.join("b.md");
    let pic = real_dir.join("pic.png");
    let pic_via_sym = sym_dir.join("pic.png");
    let secret = outside.join("secret.md");
    write(
        &a,
        "[b](sym/b.md) [root](/sym/b.md) ![pic](sym/pic.png) [out](escape/secret.md)",
    );
    write(&b, "# b");
    write(&pic, "png");
    write(&secret, "secret");

    server.open(&a, Some(false));
    let page = server.get(&format!("/?file={}", query(&a)));
    assert_eq!(page.status, 200);
    // Links and images through a symlinked directory register under the real
    // parent directory, matching what the CLI's resolve_file sends to /open.
    let expected_link = format!(
        "href=\"/?file={}&amp;surface=tab&amp;key={}\"",
        query(&b),
        server.key
    );
    assert_eq!(page.body.matches(&expected_link).count(), 2);
    assert!(page.body.contains(&format!(
        "src=\"/image?file={}&amp;key={}\"",
        query(&pic),
        server.key
    )));
    assert!(!page.body.contains(&query(&secret)));
    assert_eq!(
        server.get(&format!("/?file={}", query(&secret))).status,
        404
    );

    let stream = server.events(&format!("/events?file={}&surface=tab", query(&b)));
    assert_eq!(stream.status, 200);
    // Both spellings refer to the same channel and viewer count.
    assert_eq!(
        server.get(&format!("/viewers?file={}", query(&b))).json()["count"],
        1
    );
    assert_eq!(
        server
            .get(&format!("/viewers?file={}", query(&b_via_sym)))
            .json()["count"],
        1
    );
    assert_eq!(
        server
            .get(&format!("/image?file={}", query(&pic_via_sym)))
            .status,
        200
    );

    // Opening the canonical path from the CLI reloads the tab that followed
    // the link through the symlinked directory.
    assert_eq!(server.open(&b, Some(false)).status, 200);
    assert!(stream.reloaded(RELOAD_WAIT));
}

#[test]
fn bare_root_shows_the_current_file() {
    let server = Server::start();
    let page = server.get("/");
    assert_eq!(page.status, 200);
    assert!(page.body.contains("No file selected."));

    let (_dir, root) = workdir();
    let pane = root.join("pane.md");
    let tab = root.join("tab.md");
    write(&pane, "pane body");
    write(&tab, "tab body");
    server.open(&pane, None);
    server.open(&tab, Some(false));
    let page = server.get("/?surface=pane");
    assert!(page.body.contains("pane body"));
    assert!(
        page.body
            .contains(&format!("\"/events?surface=pane&key={}\"", server.key))
    );
}

#[test]
fn every_page_gets_its_own_nonce() {
    let server = Server::start();
    let nonce = |reply: &Reply| {
        let csp = reply.header("content-security-policy").unwrap().to_owned();
        let start = csp.find("'nonce-").unwrap() + "'nonce-".len();
        let end = start + csp[start..].find('\'').unwrap();
        assert!(csp.starts_with("default-src 'none'; script-src 'nonce-"));
        csp[start..end].to_owned()
    };
    let first = server.get("/");
    let second = server.get("/");
    let (a, b) = (nonce(&first), nonce(&second));
    assert_ne!(a, b);
    assert_eq!(first.body.matches(&format!("nonce=\"{a}\"")).count(), 3);
}

#[test]
fn mermaid_runs_in_strict_mode() {
    let server = Server::start();
    let body = server.get("/").body;
    assert!(body.contains("securityLevel: \"strict\""));
    let es = body.find("new EventSource(").unwrap();
    let hljs = body.find("hljs.highlightAll()").unwrap();
    let mermaid = body.find("mermaid.initialize(").unwrap();
    assert!(es < hljs && es < mermaid);
}

#[test]
fn assets_are_embedded() {
    let server = Server::start();
    for (path, content_type) in [
        ("/assets/github-markdown.css", "text/css; charset=utf-8"),
        ("/assets/hljs-light.css", "text/css; charset=utf-8"),
        ("/assets/hljs-dark.css", "text/css; charset=utf-8"),
        ("/assets/highlight.js", "text/javascript; charset=utf-8"),
        ("/assets/mermaid.min.js", "text/javascript; charset=utf-8"),
    ] {
        let reply = server.get(path);
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(reply.header("content-type"), Some(content_type), "{path}");
        assert!(!reply.body.is_empty(), "{path}");
    }
}

#[test]
fn saving_reloads_only_the_pages_showing_that_file() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let a = root.join("a.md");
    let b = root.join("b.md");
    write(&a, "a");
    write(&b, "b");
    server.open(&a, Some(false));
    server.open(&b, Some(false));

    let on_a = server.events(&format!("/events?file={}", query(&a)));
    let on_b = server.events(&format!("/events?file={}", query(&b)));
    assert_eq!(on_a.status, 200);
    settle();

    write(&a, "a, edited");
    assert!(on_a.reloaded(RELOAD_WAIT), "a's page should reload");
    assert!(!on_b.reloaded(QUIET_WAIT), "b's page should not reload");
}

#[test]
fn saving_by_rename_still_reloads() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    write(&doc, "one");
    server.open(&doc, Some(false));
    let page = server.events(&format!("/events?file={}", query(&doc)));
    settle();

    for round in ["two", "three"] {
        let temp = root.join(".doc.md.swp");
        write(&temp, round);
        std::fs::rename(&temp, &doc).unwrap();
        assert!(page.reloaded(RELOAD_WAIT), "save {round} should reload");
        // Let the debounce settle so the next round is a separate reload.
        while page.reloaded(Duration::from_millis(300)) {}
    }
}

#[test]
fn bare_root_follows_the_current_file() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let first = root.join("first.md");
    let second = root.join("second.md");
    write(&first, "1");
    write(&second, "2");
    server.open(&first, None);
    let page = server.events("/events?surface=pane");
    settle();

    // A tab preview does not move a bare /.
    server.open(&second, Some(false));
    assert!(!page.reloaded(QUIET_WAIT));

    // A pane preview does, and the page follows the new file's saves.
    server.open(&second, None);
    assert!(page.reloaded(RELOAD_WAIT));
    while page.reloaded(Duration::from_millis(300)) {}
    settle();
    write(&second, "2, edited");
    assert!(page.reloaded(RELOAD_WAIT));
}

#[test]
fn opening_again_reloads_the_open_pages() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    write(&doc, "doc");
    server.open(&doc, Some(false));
    let page = server.events(&format!("/events?file={}", query(&doc)));
    server.open(&doc, Some(false));
    assert!(page.reloaded(RELOAD_WAIT));
}

#[test]
fn open_with_reload_false_registers_without_reloading() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let first = root.join("first.md");
    let second = root.join("second.md");
    write(&first, "first");
    write(&second, "second");
    assert_eq!(server.open(&first, Some(true)).status, 200);

    let on_first = server.events(&format!("/events?file={}", query(&first)));
    let on_bare = server.events("/events?surface=pane");
    settle();

    // Re-opening the same file with reload: false does not broadcast a reload.
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(&serde_json::json!({ "path": first, "current": true, "reload": false }).to_string()),
    );
    assert_eq!(reply.status, 200);
    assert!(!on_first.reloaded(QUIET_WAIT));
    assert!(!on_bare.reloaded(QUIET_WAIT));

    // Editing `first` right before a reload: false /open on the same file must
    // preserve the active watch so other connected viewers still reload.
    write(&first, "first, edited");
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(&serde_json::json!({ "path": first, "current": true, "reload": false }).to_string()),
    );
    assert_eq!(reply.status, 200);
    assert!(on_first.reloaded(RELOAD_WAIT));
    assert!(on_bare.reloaded(RELOAD_WAIT));
    while on_first.reloaded(Duration::from_millis(300)) {}
    while on_bare.reloaded(Duration::from_millis(300)) {}

    // Opening a new file with reload: false registers it, updates last_opened,
    // and retargets the bare `/` watcher without broadcasting a competing reload.
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(&serde_json::json!({ "path": second, "current": true, "reload": false }).to_string()),
    );
    assert_eq!(reply.status, 200);
    assert_eq!(
        server.get(&format!("/?file={}", query(&second))).status,
        200
    );
    assert_eq!(
        server.get("/health").json()["file"],
        second.to_str().unwrap()
    );
    assert!(!on_bare.reloaded(QUIET_WAIT));

    // Saving the new file still triggers a watcher reload on bare `/`.
    write(&second, "second, edited");
    assert!(on_bare.reloaded(RELOAD_WAIT));
    while on_bare.reloaded(Duration::from_millis(300)) {}

    // Independent channel control: reload: false with reload_current: true
    // suppresses the file channel while still moving bare `/` to `first`.
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(
            &serde_json::json!({
                "path": first,
                "current": true,
                "reload": false,
                "reload_current": true,
            })
            .to_string(),
        ),
    );
    assert_eq!(reply.status, 200);
    assert!(!on_first.reloaded(QUIET_WAIT));
    assert!(on_bare.reloaded(RELOAD_WAIT));
    while on_bare.reloaded(Duration::from_millis(300)) {}

    // And reload: true with reload_current: false reloads the file channel
    // while leaving bare `/` quiet.
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(
            &serde_json::json!({
                "path": first,
                "current": true,
                "reload": true,
                "reload_current": false,
            })
            .to_string(),
        ),
    );
    assert_eq!(reply.status, 200);
    assert!(on_first.reloaded(RELOAD_WAIT));
    assert!(!on_bare.reloaded(QUIET_WAIT));
    while on_first.reloaded(Duration::from_millis(300)) {}

    // If a watched directory is deleted and recreated while viewers remain
    // connected, a reload: false /open on the same file still refreshes both
    // the file and bare `/` directory watches (even if the OS reuses the inode).
    let sub = root.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let nested = sub.join("nested.md");
    write(&nested, "v1");
    assert_eq!(server.open(&nested, Some(true)).status, 200);
    while on_bare.reloaded(Duration::from_millis(300)) {}
    let on_nested = server.events(&format!("/events?file={}", query(&nested)));
    settle();

    std::fs::remove_dir_all(&sub).unwrap();
    std::fs::create_dir(&sub).unwrap();
    write(&nested, "v2");
    let reply = server.request(
        "POST",
        "/open",
        &[("content-type", "application/json")],
        Some(&serde_json::json!({ "path": nested, "current": true, "reload": false }).to_string()),
    );
    assert_eq!(reply.status, 200);
    while on_nested.reloaded(Duration::from_millis(300)) {}
    while on_bare.reloaded(Duration::from_millis(300)) {}
    settle();

    write(&nested, "v3");
    assert!(on_nested.reloaded(RELOAD_WAIT));
    assert!(on_bare.reloaded(RELOAD_WAIT));
}

#[test]
fn viewers_count_connected_tabs_only() {
    let server = Server::start();
    let (_dir, root) = workdir();
    let doc = root.join("doc.md");
    write(&doc, "doc");
    server.open(&doc, Some(false));
    let viewers = || {
        server.get(&format!("/viewers?file={}", query(&doc))).json()["count"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(viewers(), 0);

    let tab = server.events(&format!("/events?file={}&surface=tab", query(&doc)));
    let _pane = server.events(&format!("/events?file={}&surface=pane", query(&doc)));
    let _unknown = server.events(&format!("/events?file={}&surface=what", query(&doc)));
    assert_eq!(viewers(), 2);

    // A page that goes away stops counting once the server notices.
    tab.close();
    let deadline = Instant::now() + Duration::from_secs(10);
    while viewers() != 1 {
        assert!(
            Instant::now() < deadline,
            "the closed tab was never dropped"
        );
        thread::sleep(Duration::from_millis(200));
    }

    let reply = server.request(
        "GET",
        &format!("/viewers?file={}", query(&doc)),
        &[("origin", "https://evil.example")],
        None,
    );
    assert_eq!(reply.status, 403);
}

#[test]
fn shutdown_stops_the_server() {
    let mut server = Server::start();
    let reply = server.request("POST", "/shutdown", &[("origin", "http://x")], None);
    assert_eq!(reply.status, 403);
    let reply = server.anonymous("POST", "/shutdown", &[], None);
    assert_eq!(reply.status, 401);
    let reply = server.request("POST", "/shutdown", &[], None);
    assert_eq!(reply.json(), serde_json::json!({ "ok": true }));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "the server did not exit");
        thread::sleep(Duration::from_millis(50));
    }
}
