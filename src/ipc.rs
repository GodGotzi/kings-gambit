//! Local IPC between kg's helper commands (`kg askpass`, `kg run`) and the running TUI.
//!
//! The TUI listens on a Unix socket in kg's private state directory (mode 0700, the
//! socket itself 0600). A client sends one request as a JSON line and reads JSON line
//! replies. Passwords only ever travel over this socket, never through a file.
//!
//! Protocol (one JSON object per line):
//! - askpass: client sends `{"kind":"askpass","prompt":..,"command":..,"session":..}`,
//!   the TUI answers once with `{"reply":"secret","secret":..}` or
//!   `{"reply":"denied","reason":..}`.
//! - run: client sends `{"kind":"run","argv":[..],"cwd":..,"session":..}`, the TUI
//!   answers `{"reply":"started","shell":<name>}` once the user approved and the
//!   command runs in a shell pane (its output goes to `shelllog::log_path(name)`),
//!   then `{"reply":"exit","code":N}` when it ends; or `{"reply":"denied",..}`.

// The protocol is only spoken over a Unix socket; elsewhere nothing constructs it.
#![cfg_attr(not(unix), allow(dead_code))]

use serde_json::{Value, json};
use std::path::PathBuf;

/// Longest request or reply line accepted.
pub const MAX_LINE: usize = 64 * 1024;

pub fn socket_path() -> PathBuf {
    crate::hooks::state_dir().join("kg.sock")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// A password prompt from `sudo -A` (via `kg askpass`).
    Askpass {
        prompt: String,
        /// The command line of the process asking (usually `sudo ...`), if known.
        command: Option<String>,
        /// `CLAUDE_CODE_SESSION_ID` of the asking Claude session, if any.
        session: Option<String>,
    },
    /// Run a command in a shell pane after the user approved it (`kg run -- ...`).
    Run {
        argv: Vec<String>,
        cwd: PathBuf,
        session: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Secret(String),
    Denied(String),
    Started { shell: String },
    Exit { code: i32 },
}

fn opt_str(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl Request {
    pub fn to_line(&self) -> String {
        let v = match self {
            Request::Askpass {
                prompt,
                command,
                session,
            } => {
                json!({"kind": "askpass", "prompt": prompt, "command": command, "session": session})
            }
            Request::Run { argv, cwd, session } => json!({
                "kind": "run", "argv": argv, "cwd": cwd.to_string_lossy(), "session": session
            }),
        };
        let mut s = v.to_string();
        s.push('\n');
        s
    }

    pub fn parse(line: &str) -> Option<Request> {
        let v: Value = serde_json::from_str(line.trim()).ok()?;
        match v.get("kind")?.as_str()? {
            "askpass" => Some(Request::Askpass {
                prompt: opt_str(&v, "prompt").unwrap_or_else(|| "Password:".into()),
                command: opt_str(&v, "command"),
                session: opt_str(&v, "session"),
            }),
            "run" => {
                let argv: Vec<String> = v
                    .get("argv")?
                    .as_array()?
                    .iter()
                    .map(|a| a.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?;
                if argv.is_empty() {
                    return None;
                }
                Some(Request::Run {
                    argv,
                    cwd: PathBuf::from(opt_str(&v, "cwd")?),
                    session: opt_str(&v, "session"),
                })
            }
            _ => None,
        }
    }
}

impl Reply {
    pub fn to_line(&self) -> String {
        let v = match self {
            Reply::Secret(s) => json!({"reply": "secret", "secret": s}),
            Reply::Denied(r) => json!({"reply": "denied", "reason": r}),
            Reply::Started { shell } => json!({"reply": "started", "shell": shell}),
            Reply::Exit { code } => json!({"reply": "exit", "code": code}),
        };
        let mut s = v.to_string();
        s.push('\n');
        s
    }

    pub fn parse(line: &str) -> Option<Reply> {
        let v: Value = serde_json::from_str(line.trim()).ok()?;
        match v.get("reply")?.as_str()? {
            "secret" => Some(Reply::Secret(v.get("secret")?.as_str()?.to_owned())),
            "denied" => Some(Reply::Denied(opt_str(&v, "reason").unwrap_or_default())),
            "started" => Some(Reply::Started {
                shell: opt_str(&v, "shell")?,
            }),
            "exit" => Some(Reply::Exit {
                code: i32::try_from(v.get("code")?.as_i64()?).ok()?,
            }),
            _ => None,
        }
    }
}

/// Overwrite a secret's bytes before dropping it.
pub fn wipe(s: &mut String) {
    let mut v = std::mem::take(s).into_bytes();
    v.fill(0);
    std::hint::black_box(&v);
}

#[cfg(unix)]
#[allow(unused_imports)] // used by the TUI and the helper commands
pub use unix::*;

#[cfg(unix)]
mod unix {
    use super::{MAX_LINE, Reply, Request, socket_path};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    /// Read one line (without the newline), at most `MAX_LINE` bytes. `None` at EOF.
    fn read_line<R: BufRead>(r: &mut R) -> io::Result<Option<String>> {
        let mut buf = Vec::new();
        let n = r.take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
        while buf.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
            buf.pop();
        }
        String::from_utf8(buf)
            .map(Some)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
    }

    // ------------------------------------------------------------ client

    /// A connection from a helper command to the running TUI.
    pub struct Client {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl Client {
        pub fn connect_to(path: &std::path::Path) -> io::Result<Client> {
            let s = UnixStream::connect(path)?;
            Ok(Client {
                reader: BufReader::new(s.try_clone()?),
                writer: s,
            })
        }

        pub fn send(&mut self, req: &Request) -> io::Result<()> {
            self.writer.write_all(req.to_line().as_bytes())?;
            self.writer.flush()
        }

        /// Next reply, waiting at most `timeout` (`None` = forever). `Ok(None)`: the TUI
        /// closed the connection (it quit).
        pub fn recv(&mut self, timeout: Option<Duration>) -> io::Result<Option<Reply>> {
            // macOS refuses (EINVAL) once the peer has closed its end; the read below then
            // still returns the buffered replies or EOF, so the error is not worth failing on.
            let _ = self.reader.get_ref().set_read_timeout(timeout);
            loop {
                match read_line(&mut self.reader)? {
                    None => return Ok(None),
                    Some(l) if l.trim().is_empty() => continue,
                    Some(l) => {
                        return Reply::parse(&l).map(Some).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "bad reply")
                        });
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ server

    /// The TUI's end of one client connection.
    pub struct Conn {
        stream: UnixStream,
    }

    impl Conn {
        /// Send a reply; errors (client gone) are returned but usually ignored.
        pub fn reply(&mut self, r: &Reply) -> io::Result<()> {
            let mut line = r.to_line();
            let res = self
                .stream
                .write_all(line.as_bytes())
                .and_then(|_| self.stream.flush());
            super::wipe(&mut line);
            res
        }

        /// True once the client hung up (e.g. sudo was interrupted).
        pub fn is_closed(&self) -> bool {
            use std::os::fd::AsRawFd;
            let mut b = [0u8; 1];
            // SAFETY: recv into a valid 1-byte buffer on our own open socket; MSG_PEEK
            // leaves the data in place and MSG_DONTWAIT never blocks.
            let n = unsafe {
                libc::recv(
                    self.stream.as_raw_fd(),
                    b.as_mut_ptr().cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            n == 0
        }
    }

    pub struct Incoming {
        pub request: Request,
        pub conn: Conn,
    }

    /// The TUI's listening socket. Removes the socket file when dropped.
    pub struct Server {
        path: PathBuf,
    }

    #[derive(Debug)]
    pub enum BindError {
        /// Another kg TUI already owns the socket.
        InUse,
        Io(io::Error),
    }

    impl Server {
        /// Bind the socket and accept connections on a background thread; each parsed
        /// request is sent to `tx`. Invalid requests are dropped.
        pub fn start(tx: Sender<Incoming>) -> Result<Server, BindError> {
            Self::start_at(socket_path(), tx)
        }

        pub fn start_at(path: PathBuf, tx: Sender<Incoming>) -> Result<Server, BindError> {
            if let Some(dir) = path.parent() {
                crate::hooks::ensure_private_dir(dir).map_err(BindError::Io)?;
            }
            if UnixStream::connect(&path).is_ok() {
                return Err(BindError::InUse);
            }
            let _ = std::fs::remove_file(&path); // stale socket of a crashed kg
            let listener = UnixListener::bind(&path).map_err(BindError::Io)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(BindError::Io)?;
            std::thread::Builder::new()
                .name("kg-ipc".into())
                .spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let tx = tx.clone();
                        // A slow or silent client must not block the others.
                        let _ = std::thread::Builder::new()
                            .name("kg-ipc-conn".into())
                            .spawn(move || {
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let Ok(read) = stream.try_clone() else {
                                    return;
                                };
                                let mut r = BufReader::new(read);
                                let Ok(Some(line)) = read_line(&mut r) else {
                                    return;
                                };
                                let Some(request) = Request::parse(&line) else {
                                    return;
                                };
                                let _ = stream.set_read_timeout(None);
                                let _ = tx.send(Incoming {
                                    request,
                                    conn: Conn { stream },
                                });
                            });
                    }
                })
                .map_err(BindError::Io)?;
            Ok(Server { path })
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        for r in [
            Request::Askpass {
                prompt: "[sudo] password for al: ".into(),
                command: Some("sudo pacman -Syu".into()),
                session: None,
            },
            Request::Run {
                argv: vec![
                    "sudo".into(),
                    "systemctl".into(),
                    "restart".into(),
                    "x y".into(),
                ],
                cwd: PathBuf::from("/tmp/a b"),
                session: Some("abc".into()),
            },
        ] {
            let line = r.to_line();
            assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
            assert_eq!(Request::parse(&line), Some(r));
        }
        assert_eq!(
            Request::parse(r#"{"kind":"run","argv":[],"cwd":"/"}"#),
            None
        );
        assert_eq!(Request::parse(r#"{"kind":"nope"}"#), None);
        assert_eq!(Request::parse("garbage"), None);
    }

    #[test]
    fn reply_roundtrip() {
        for r in [
            Reply::Secret("p\"w\nd".into()),
            Reply::Denied("no".into()),
            Reply::Started {
                shell: "run-1".into(),
            },
            Reply::Exit { code: -9 },
        ] {
            let line = r.to_line();
            assert_eq!(line.matches('\n').count(), 1, "{line}");
            assert_eq!(Reply::parse(&line), Some(r));
        }
    }

    #[test]
    fn wipe_clears() {
        let mut s = String::from("hunter2");
        wipe(&mut s);
        assert!(s.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn socket_askpass_and_run() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("kg-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("kg.sock");
        let (tx, rx) = mpsc::channel();
        let server = Server::start_at(path.clone(), tx).unwrap();
        // A second server on the same socket refuses.
        let (tx2, _rx2) = mpsc::channel();
        assert!(matches!(
            Server::start_at(path.clone(), tx2),
            Err(BindError::InUse)
        ));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut c = Client::connect_to(&path).unwrap();
        let req = Request::Askpass {
            prompt: "pw".into(),
            command: None,
            session: None,
        };
        c.send(&req).unwrap();
        let mut inc = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(inc.request, req);
        inc.conn.reply(&Reply::Secret("s3cret".into())).unwrap();
        assert_eq!(
            c.recv(Some(Duration::from_secs(5))).unwrap(),
            Some(Reply::Secret("s3cret".into()))
        );

        let mut c = Client::connect_to(&path).unwrap();
        c.send(&Request::Run {
            argv: vec!["true".into()],
            cwd: "/".into(),
            session: None,
        })
        .unwrap();
        let mut inc = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        inc.conn
            .reply(&Reply::Started {
                shell: "run-1".into(),
            })
            .unwrap();
        inc.conn.reply(&Reply::Exit { code: 0 }).unwrap();
        drop(inc);
        assert_eq!(
            c.recv(None).unwrap(),
            Some(Reply::Started {
                shell: "run-1".into()
            })
        );
        assert_eq!(c.recv(None).unwrap(), Some(Reply::Exit { code: 0 }));
        assert_eq!(c.recv(None).unwrap(), None); // server side closed

        drop(server);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
