//! `sudo` support: `kg askpass` (the `SUDO_ASKPASS` helper that asks for the password in the
//! kg TUI), its installer (`env.SUDO_ASKPASS` in Claude's settings.json plus a wrapper script)
//! and the note kg's SessionStart hook gives Claude about it.
//!
//! The password only travels over kg's private socket (see `ipc`) and leaves `kg askpass` on
//! stdout, which `sudo -A` reads. It is never logged or written to a file.

use serde_json::Value;

/// Prompt used when sudo passes none.
pub const DEFAULT_PROMPT: &str = "Password:";
/// Claude Code caps a hook's injected context at 10,000 characters.
const CONTEXT_CAP: usize = 10_000;

/// What the SessionStart hook tells Claude when kg's askpass is installed.
#[cfg(unix)]
pub const NOTE: &str = "[King's Gambit] For commands that need root use `sudo -A <cmd>`: the user \
types the password in kg; never ask the user for their password. For interactive commands (other \
password prompts, installers asking questions) use `kg run -- <cmd>`: the user approves and answers \
in kg, you get the output and exit code (run long ones in the background). Terminals the user \
shared with you: `kg shell list`, `kg shell tail <name>`.";

/// The prompt from `kg askpass`'s arguments (sudo passes it as one argument).
pub fn prompt_from_args(args: &[String]) -> String {
    let p = args.join(" ");
    if p.trim().is_empty() {
        DEFAULT_PROMPT.into()
    } else {
        p
    }
}

/// A Linux `/proc/<pid>/cmdline` (NUL-separated) as one line, at most 4 KiB.
pub fn format_cmdline(raw: &[u8]) -> Option<String> {
    let parts: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    clean_command(&parts.join(" "))
}

/// Trim, drop empty, cap at 4 KiB on a char boundary.
fn clean_command(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut cut = s.len().min(4096);
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(s[..cut].to_owned())
}

fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Add `note` to the `additionalContext` of a hook's stdout JSON (`hook_json`, e.g. from the
/// forks module), or make a new one. Stays within Claude Code's 10,000-char cap.
pub fn add_note(event: &str, hook_json: Option<String>, note: Option<&str>) -> Option<String> {
    let Some(note) = note else {
        return hook_json;
    };
    let existing = hook_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<Value>(j).ok())
        .and_then(|v| {
            v.get("hookSpecificOutput")?
                .get("additionalContext")?
                .as_str()
                .map(str::to_owned)
        })
        .filter(|c| !c.trim().is_empty());
    let note = truncate_chars(note, CONTEXT_CAP);
    let text = match existing {
        Some(ctx) => {
            let room = CONTEXT_CAP.saturating_sub(note.chars().count() + 2);
            format!("{}\n\n{note}", truncate_chars(&ctx, room))
        }
        None => note.to_owned(),
    };
    Some(crate::forks::hook_output(event, &text))
}

/// The note for Claude's SessionStart hook, if kg's askpass is installed.
#[cfg(unix)]
pub fn session_note() -> Option<&'static str> {
    is_installed(&crate::hooks::claude_settings_path(), &wrapper_path()).then_some(NOTE)
}

#[cfg(not(unix))]
pub fn session_note() -> Option<&'static str> {
    None
}

// ---------------------------------------------------------------- kg askpass

#[cfg(unix)]
pub use unix::*;

#[cfg(unix)]
mod unix {
    use super::{format_cmdline, prompt_from_args};
    use crate::hooks;
    use crate::ipc::{self, Client, Reply, Request};
    use anyhow::{Result, bail};
    use serde_json::{Value, json};
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// How long `kg askpass` waits for the user to answer in kg.
    pub const ASK_TIMEOUT: Duration = Duration::from_secs(10 * 60);
    pub const NO_KG_NO_TTY: &str = "kg askpass: kg is not running and there is no terminal; start kg (it shows the password prompt) or run the command yourself";
    const WRAPPER_NAME: &str = "kg-askpass";
    /// Longest password read from the terminal.
    const SECRET_MAX: usize = 1024;

    /// A password typed on the terminal; zeroed when dropped. Pre-allocated so it is never
    /// reallocated (which would leave copies behind).
    pub struct SecretBuf(Vec<u8>);

    impl SecretBuf {
        pub fn new() -> Self {
            SecretBuf(Vec::with_capacity(SECRET_MAX))
        }
        pub fn push(&mut self, b: u8) {
            if self.0.len() < SECRET_MAX {
                self.0.push(b);
            }
        }
        /// Remove the last (UTF-8) character.
        pub fn pop_char(&mut self) {
            while let Some(b) = self.0.pop() {
                let continuation = b & 0xC0 == 0x80;
                // Overwrite the removed byte in the spare capacity too.
                self.0.push(0);
                self.0.pop();
                if !continuation {
                    break;
                }
            }
        }
        pub fn clear(&mut self) {
            self.0.fill(0);
            self.0.clear();
        }
        pub fn bytes(&self) -> &[u8] {
            &self.0
        }
    }

    impl Drop for SecretBuf {
        fn drop(&mut self) {
            self.clear();
            std::hint::black_box(&self.0);
        }
    }

    /// Why the terminal fallback produced no password.
    #[derive(Debug)]
    pub enum TtyError {
        NoTty,
        Cancelled,
        Io(io::Error),
    }

    /// The command line of our parent process (sudo), if it can be read.
    pub fn parent_command() -> Option<String> {
        let ppid = std::os::unix::process::parent_id();
        #[cfg(target_os = "linux")]
        {
            format_cmdline(&fs::read(format!("/proc/{ppid}/cmdline")).ok()?)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = format_cmdline; // used on Linux only
            let out = std::process::Command::new("ps")
                .args(["-o", "args=", "-p", &ppid.to_string()])
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            super::clean_command(&String::from_utf8_lossy(&out.stdout))
        }
    }

    fn env_session() -> Option<String> {
        std::env::var("CLAUDE_CODE_SESSION_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// `kg askpass [PROMPT...]`; returns the exit code.
    pub fn askpass(args: &[String]) -> i32 {
        let req = Request::Askpass {
            prompt: prompt_from_args(args),
            command: parent_command(),
            session: env_session(),
        };
        let code = askpass_with(
            &ipc::socket_path(),
            &req,
            ASK_TIMEOUT,
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
            read_tty_password,
        );
        let _ = io::stdout().flush();
        code
    }

    fn print_secret(out: &mut dyn Write, secret: &[u8]) -> io::Result<()> {
        out.write_all(secret)?;
        out.write_all(b"\n")?;
        out.flush()
    }

    /// Ask the kg TUI listening on `sock` for the password; when none is running, use
    /// `fallback` (the terminal prompt). Prints the password + `\n` to `out`.
    pub fn askpass_with(
        sock: &Path,
        req: &Request,
        timeout: Duration,
        out: &mut dyn Write,
        err: &mut dyn Write,
        fallback: impl FnOnce(&str) -> Result<SecretBuf, TtyError>,
    ) -> i32 {
        let prompt = match req {
            Request::Askpass { prompt, .. } => prompt.as_str(),
            Request::Run { .. } => "Password:",
        };
        let Ok(mut client) = Client::connect_to(sock) else {
            return match fallback(prompt) {
                Ok(secret) => match print_secret(out, secret.bytes()) {
                    Ok(()) => 0,
                    Err(_) => 1,
                },
                Err(TtyError::NoTty) => {
                    let _ = writeln!(err, "{}", NO_KG_NO_TTY);
                    1
                }
                Err(TtyError::Cancelled) => {
                    let _ = writeln!(err, "kg askpass: cancelled");
                    1
                }
                Err(TtyError::Io(e)) => {
                    let _ = writeln!(err, "kg askpass: reading the password failed: {e}");
                    1
                }
            };
        };
        if let Err(e) = client.send(req) {
            let _ = writeln!(err, "kg: could not reach kg: {e}");
            return 1;
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                let _ = writeln!(
                    err,
                    "kg: no answer to the password prompt in kg within {} min",
                    timeout.as_secs().div_ceil(60)
                );
                return 1;
            }
            match client.recv(Some(left)) {
                Ok(Some(Reply::Secret(mut s))) => {
                    let res = print_secret(out, s.as_bytes());
                    ipc::wipe(&mut s);
                    return if res.is_ok() { 0 } else { 1 };
                }
                Ok(Some(Reply::Denied(_))) => {
                    let _ = writeln!(err, "kg: password request denied");
                    return 1;
                }
                Ok(Some(_)) => continue, // not an askpass reply; ignore
                Ok(None) => {
                    let _ = writeln!(err, "kg: kg closed before the password was entered");
                    return 1;
                }
                Err(e) if is_timeout(&e) => continue,
                Err(e) => {
                    let _ = writeln!(err, "kg: lost the connection to kg: {e}");
                    return 1;
                }
            }
        }
    }

    pub fn is_timeout(e: &io::Error) -> bool {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    }

    /// Restores the terminal settings when dropped (every return path).
    struct TermRestore {
        fd: i32,
        orig: libc::termios,
    }

    impl Drop for TermRestore {
        fn drop(&mut self) {
            // SAFETY: fd is our open /dev/tty; orig came from tcgetattr on it.
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
        }
    }

    /// Prompt on /dev/tty with echo off. Byte-wise (non-canonical, signals off) so Ctrl+C
    /// cancels cleanly instead of killing us with echo still off.
    pub fn read_tty_password(prompt: &str) -> Result<SecretBuf, TtyError> {
        use std::os::fd::AsRawFd;
        let tty = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|_| TtyError::NoTty)?;
        let fd = tty.as_raw_fd();
        // SAFETY: termios is plain data; tcgetattr fills it for our open fd.
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(TtyError::NoTty);
        }
        (&tty)
            .write_all(prompt.as_bytes())
            .and_then(|_| (&tty).flush())
            .map_err(TtyError::Io)?;
        let mut raw = orig;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: valid fd and termios.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(TtyError::Io(io::Error::last_os_error()));
        }
        let restore = TermRestore { fd, orig };
        let mut secret = SecretBuf::new();
        let mut b = [0u8; 1];
        let res = loop {
            match (&tty).read(&mut b) {
                Ok(0) => break Err(TtyError::Cancelled),
                Ok(_) => match b[0] {
                    b'\r' | b'\n' => break Ok(()),
                    0x03 => break Err(TtyError::Cancelled), // Ctrl+C
                    0x04 if secret.bytes().is_empty() => break Err(TtyError::Cancelled),
                    0x04 => break Ok(()),
                    0x7f | 0x08 => secret.pop_char(),
                    0x15 => secret.clear(), // Ctrl+U
                    c if c < 0x20 => {}
                    c => secret.push(c),
                },
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(TtyError::Io(e)),
            }
        };
        std::hint::black_box(&mut b).fill(0);
        drop(restore);
        let _ = (&tty).write_all(b"\n");
        res.map(|()| secret)
    }

    // ------------------------------------------------------------ installer

    pub fn wrapper_path() -> PathBuf {
        hooks::state_dir().join(WRAPPER_NAME)
    }

    /// `sudo` needs one executable path for SUDO_ASKPASS, so a tiny script calls `kg askpass`.
    pub fn wrapper_script(kg_bin: &Path) -> String {
        format!(
            "#!/bin/sh\n# Written by kg hooks install: sudo -A asks for the password in kg.\nexec {} askpass \"$@\"\n",
            hooks::shell_quote(&kg_bin.to_string_lossy())
        )
    }

    /// A SUDO_ASKPASS value kg set (this or an older state dir's wrapper).
    fn is_ours(value: &str, wrapper: &Path) -> bool {
        Path::new(value) == wrapper
            || Path::new(value).file_name().and_then(|n| n.to_str()) == Some(WRAPPER_NAME)
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum AskpassInstall {
        Installed,
        AlreadyInstalled,
        /// `env.SUDO_ASKPASS` already points somewhere else; left alone.
        KeptExisting(String),
    }

    /// Write the wrapper (0700) unless it is already up to date. True if written.
    fn write_wrapper(path: &Path, kg_bin: &Path) -> io::Result<bool> {
        let want = wrapper_script(kg_bin);
        let current_ok = fs::read_to_string(path).is_ok_and(|c| c == want)
            && fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o700);
        if current_ok {
            return Ok(false);
        }
        hooks::write_private(path, want.as_bytes())?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(true)
    }

    fn askpass_value(root: &Value) -> Option<&Value> {
        root.get("env")?.get("SUDO_ASKPASS")
    }

    /// Set `env.SUDO_ASKPASS` in `settings` to `wrapper` (written to call `kg_bin`).
    /// Idempotent; backs the settings up once; keeps a foreign SUDO_ASKPASS.
    pub fn install(settings: &Path, wrapper: &Path, kg_bin: &Path) -> Result<AskpassInstall> {
        let existed = fs::symlink_metadata(settings).is_ok();
        let orig = hooks::load_settings(settings)?;
        let mut root = orig.clone().unwrap_or_else(|| json!({}));
        let Some(wrapper_str) = wrapper.to_str() else {
            bail!("{} is not valid UTF-8", wrapper.display());
        };
        match root.get("env") {
            None | Some(Value::Null) | Some(Value::Object(_)) => {}
            Some(_) => bail!(
                "\"env\" in {} is not an object; not modifying it",
                settings.display()
            ),
        }
        match askpass_value(&root) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if is_ours(s, wrapper) => {}
            Some(Value::String(s)) => return Ok(AskpassInstall::KeptExisting(s.clone())),
            Some(other) => return Ok(AskpassInstall::KeptExisting(other.to_string())),
        }
        write_wrapper(wrapper, kg_bin)?;
        let obj = root.as_object_mut().expect("checked object");
        if !obj.get("env").is_some_and(Value::is_object) {
            obj.insert("env".into(), json!({}));
        }
        obj["env"]
            .as_object_mut()
            .expect("env object")
            .insert("SUDO_ASKPASS".into(), json!(wrapper_str));
        if orig.as_ref() == Some(&root) {
            return Ok(AskpassInstall::AlreadyInstalled);
        }
        let backup = hooks::backup_path(settings);
        if existed && !backup.exists() {
            fs::copy(hooks::real_path(settings), &backup)?;
        }
        hooks::write_settings(settings, &root)?;
        Ok(AskpassInstall::Installed)
    }

    /// Remove kg's SUDO_ASKPASS (and an `env` that became empty) and the wrapper.
    /// True if anything changed.
    pub fn uninstall(settings: &Path, wrapper: &Path) -> Result<bool> {
        let mut changed = false;
        if let Some(mut root) = hooks::load_settings(settings)?
            && askpass_value(&root)
                .and_then(Value::as_str)
                .is_some_and(|s| is_ours(s, wrapper))
        {
            let obj = root.as_object_mut().expect("checked object");
            let env = obj
                .get_mut("env")
                .and_then(Value::as_object_mut)
                .expect("env object");
            env.remove("SUDO_ASKPASS");
            if env.is_empty() {
                obj.remove("env");
            }
            hooks::write_settings(settings, &root)?;
            changed = true;
        }
        match fs::remove_file(wrapper) {
            Ok(()) => changed = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(changed)
    }

    /// SUDO_ASKPASS points at our wrapper and the wrapper exists.
    pub fn is_installed(settings: &Path, wrapper: &Path) -> bool {
        matches!(hooks::load_settings(settings), Ok(Some(r))
            if askpass_value(&r).and_then(Value::as_str).is_some_and(|s| Path::new(s) == wrapper))
            && wrapper.is_file()
    }

    /// A SUDO_ASKPASS that is not kg's, if any.
    pub fn foreign_value(settings: &Path, wrapper: &Path) -> Option<String> {
        let root = hooks::load_settings(settings).ok()??;
        match askpass_value(&root)? {
            Value::String(s) if is_ours(s, wrapper) => None,
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    }

    // `kg hooks install / uninstall / status` lines.

    pub fn report_install(settings: &Path, kg_bin: &Path) -> Result<()> {
        let wrapper = wrapper_path();
        match install(settings, &wrapper, kg_bin)? {
            AskpassInstall::Installed => println!(
                "sudo askpass: installed (SUDO_ASKPASS={}); `sudo -A` asks for the password in kg",
                wrapper.display()
            ),
            AskpassInstall::AlreadyInstalled => println!("sudo askpass: installed"),
            AskpassInstall::KeptExisting(v) => println!(
                "sudo askpass: kept your existing SUDO_ASKPASS ({v}); remove it from env in {} to let kg ask for sudo passwords",
                settings.display()
            ),
        }
        Ok(())
    }

    pub fn report_uninstall(settings: &Path) -> Result<()> {
        if uninstall(settings, &wrapper_path())? {
            println!("kg sudo askpass removed");
        }
        Ok(())
    }

    pub fn report_status(settings: &Path) {
        let wrapper = wrapper_path();
        if is_installed(settings, &wrapper) {
            println!("sudo askpass: installed  ({})", wrapper.display());
        } else if let Some(v) = foreign_value(settings, &wrapper) {
            println!("sudo askpass: not installed (SUDO_ASKPASS is set to {v})");
        } else {
            println!("sudo askpass: not installed");
        }
    }
}

// ---------------------------------------------------------------- other platforms

#[cfg(not(unix))]
pub fn askpass(_args: &[String]) -> i32 {
    let _ = (prompt_from_args, format_cmdline, clean_command);
    eprintln!("kg askpass: not supported on this platform");
    1
}

#[cfg(not(unix))]
pub fn report_install(
    _settings: &std::path::Path,
    _kg_bin: &std::path::Path,
) -> anyhow::Result<()> {
    println!("sudo askpass: skipped (not supported on this platform)");
    Ok(())
}

#[cfg(not(unix))]
pub fn report_uninstall(_settings: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub fn report_status(_settings: &std::path::Path) {
    println!("sudo askpass: not supported on this platform");
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_and_cmdline() {
        assert_eq!(prompt_from_args(&[]), "Password:");
        assert_eq!(prompt_from_args(&["  ".into()]), "Password:");
        assert_eq!(
            prompt_from_args(&["[sudo] password for al: ".into()]),
            "[sudo] password for al: "
        );
        assert_eq!(prompt_from_args(&["a".into(), "b".into()]), "a b");
        assert_eq!(
            format_cmdline(b"sudo\0-A\0pacman\0-Syu\0").as_deref(),
            Some("sudo -A pacman -Syu")
        );
        assert_eq!(format_cmdline(b""), None);
        assert_eq!(format_cmdline(b"\0\0"), None);
        let long = vec![b'x'; 10_000];
        assert_eq!(format_cmdline(&long).unwrap().len(), 4096);
        assert_eq!(clean_command("  ps out\n").as_deref(), Some("ps out"));
    }

    fn ctx(json: &str) -> String {
        let v: Value = serde_json::from_str(json).unwrap();
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn note_merges_with_fork_context() {
        let note = "[King's Gambit] use sudo -A";
        assert_eq!(add_note("SessionStart", None, None), None);
        let forks = crate::forks::hook_output("SessionStart", "forks: a, b");
        assert_eq!(
            add_note("SessionStart", Some(forks.clone()), None),
            Some(forks.clone())
        );
        let out = add_note("SessionStart", None, Some(note)).unwrap();
        assert_eq!(ctx(&out), note);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        let out = add_note("SessionStart", Some(forks), Some(note)).unwrap();
        assert_eq!(ctx(&out), format!("forks: a, b\n\n{note}"));
        // A huge fork text is cut so the whole stays within the cap.
        let big = crate::forks::hook_output("SessionStart", &"é".repeat(12_000));
        let c = ctx(&add_note("SessionStart", Some(big), Some(note)).unwrap());
        assert!(c.chars().count() <= CONTEXT_CAP && c.ends_with(note));
    }

    #[cfg(unix)]
    #[test]
    fn note_text_is_short_and_mentions_commands() {
        assert!(NOTE.chars().count() < 600);
        for s in [
            "sudo -A",
            "kg run --",
            "kg shell list",
            "kg shell tail",
            "never ask",
        ] {
            assert!(NOTE.contains(s), "{s}");
        }
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use crate::ipc::{Reply, Request, Server};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "kg-sudo-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn read_json(p: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn wrapper_content_and_mode() {
        let d = tmpdir("wrap");
        let w = d.join("state/kg-askpass");
        let s = d.join("settings.json");
        assert_eq!(
            install(&s, &w, Path::new("/opt/my tools/kg")).unwrap(),
            AskpassInstall::Installed
        );
        let text = fs::read_to_string(&w).unwrap();
        assert!(text.starts_with("#!/bin/sh\n"));
        assert!(text.ends_with("exec '/opt/my tools/kg' askpass \"$@\"\n"));
        assert_eq!(
            fs::metadata(&w).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // The script really runs kg with the prompt (a stand-in "kg" echoes its args).
        let fake = d.join("fake kg");
        fs::write(&fake, "#!/bin/sh\necho \"$@\"\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            install(&s, &w, &fake).unwrap(),
            AskpassInstall::AlreadyInstalled
        );
        // A freshly written script can be "text file busy" while parallel tests fork.
        let mut tries = 0;
        let out = loop {
            match std::process::Command::new(&w)
                .arg("[sudo] password for x: ")
                .output()
            {
                Ok(o) => break o,
                Err(_) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "askpass [sudo] password for x: \n"
        );
    }

    #[test]
    fn install_uninstall_idempotent() {
        let d = tmpdir("inst");
        let w = d.join("kg-askpass");
        let s = d.join("settings.json");
        fs::write(&s, r#"{"model":"opus","env":{"FOO":"1"}}"#).unwrap();
        assert!(!is_installed(&s, &w));
        assert_eq!(
            install(&s, &w, Path::new("/a/kg")).unwrap(),
            AskpassInstall::Installed
        );
        assert!(is_installed(&s, &w));
        let v = read_json(&s);
        assert_eq!(v["env"]["SUDO_ASKPASS"], w.to_str().unwrap());
        assert_eq!(v["env"]["FOO"], "1");
        assert_eq!(v["model"], "opus");
        assert!(crate::hooks::backup_path(&s).exists());
        let before = fs::read_to_string(&s).unwrap();
        assert_eq!(
            install(&s, &w, Path::new("/a/kg")).unwrap(),
            AskpassInstall::AlreadyInstalled
        );
        assert_eq!(fs::read_to_string(&s).unwrap(), before);

        assert!(uninstall(&s, &w).unwrap());
        assert_eq!(read_json(&s), json!({"model": "opus", "env": {"FOO": "1"}}));
        assert!(!w.exists());
        assert!(!is_installed(&s, &w));
        assert!(!uninstall(&s, &w).unwrap());

        // An env object that only held our value goes away again.
        let s2 = d.join("s2.json");
        fs::write(&s2, r#"{"theme":"dark"}"#).unwrap();
        install(&s2, &w, Path::new("/a/kg")).unwrap();
        assert!(uninstall(&s2, &w).unwrap());
        assert_eq!(read_json(&s2), json!({"theme": "dark"}));
        // Missing settings file: created, nothing to back up.
        let s3 = d.join("new/settings.json");
        assert_eq!(
            install(&s3, &w, Path::new("/a/kg")).unwrap(),
            AskpassInstall::Installed
        );
        assert!(!crate::hooks::backup_path(&s3).exists());
    }

    #[test]
    fn foreign_askpass_is_kept() {
        let d = tmpdir("foreign");
        let w = d.join("kg-askpass");
        let s = d.join("settings.json");
        let text = r#"{"env":{"SUDO_ASKPASS":"/usr/lib/ssh/ssh-askpass"}}"#;
        fs::write(&s, text).unwrap();
        assert_eq!(
            install(&s, &w, Path::new("/a/kg")).unwrap(),
            AskpassInstall::KeptExisting("/usr/lib/ssh/ssh-askpass".into())
        );
        assert_eq!(fs::read_to_string(&s).unwrap(), text);
        assert!(!w.exists(), "no wrapper when not used");
        assert!(!is_installed(&s, &w));
        assert!(!uninstall(&s, &w).unwrap());
        assert_eq!(fs::read_to_string(&s).unwrap(), text);
        assert_eq!(
            foreign_value(&s, &w).as_deref(),
            Some("/usr/lib/ssh/ssh-askpass")
        );
        // An older kg wrapper path (another state dir) is ours and gets updated.
        fs::write(&s, r#"{"env":{"SUDO_ASKPASS":"/old/state/kg/kg-askpass"}}"#).unwrap();
        assert_eq!(
            install(&s, &w, Path::new("/a/kg")).unwrap(),
            AskpassInstall::Installed
        );
        assert_eq!(read_json(&s)["env"]["SUDO_ASKPASS"], w.to_str().unwrap());
        // Broken settings are left untouched.
        fs::write(&s, r#"{"env":[1]}"#).unwrap();
        assert!(install(&s, &w, Path::new("/a/kg")).is_err());
        fs::write(&s, "{ nope").unwrap();
        assert!(install(&s, &w, Path::new("/a/kg")).is_err());
        assert!(uninstall(&s, &w).is_err());
        assert_eq!(fs::read_to_string(&s).unwrap(), "{ nope");
    }

    fn ask(sock: &Path) -> (i32, String, String) {
        let req = Request::Askpass {
            prompt: "[sudo] password for al: ".into(),
            command: Some("sudo -A true".into()),
            session: Some("sess".into()),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = askpass_with(
            sock,
            &req,
            Duration::from_secs(10),
            &mut out,
            &mut err,
            |_| Err(TtyError::NoTty),
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn askpass_end_to_end_with_fake_tui() {
        let d = tmpdir("e2e");
        let sock = d.join("kg.sock");
        let (tx, rx) = mpsc::channel();
        let server = Server::start_at(sock.clone(), tx).unwrap();
        let replies = [
            Some(Reply::Secret("hunter2".into())),
            Some(Reply::Denied("no".into())),
            None, // the TUI quits without answering
        ];
        let tui = std::thread::spawn(move || {
            for r in replies {
                let mut inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
                assert_eq!(
                    inc.request,
                    Request::Askpass {
                        prompt: "[sudo] password for al: ".into(),
                        command: Some("sudo -A true".into()),
                        session: Some("sess".into()),
                    }
                );
                if let Some(r) = r {
                    inc.conn.reply(&r).unwrap();
                }
            }
        });
        assert_eq!(ask(&sock), (0, "hunter2\n".into(), String::new()));
        let (code, out, err) = ask(&sock);
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err, "kg: password request denied\n");
        let (code, out, err) = ask(&sock);
        assert_eq!((code, out.as_str()), (1, ""));
        assert!(err.contains("closed"), "{err}");
        tui.join().unwrap();
        drop(server);

        // No kg running and no terminal.
        let (code, out, err) = ask(&sock);
        assert_eq!((code, out.as_str()), (1, ""));
        assert_eq!(err.trim_end(), NO_KG_NO_TTY);
        // No kg running, the terminal prompt answers.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let req = Request::Askpass {
            prompt: "pw".into(),
            command: None,
            session: None,
        };
        let code = askpass_with(
            &sock,
            &req,
            Duration::from_secs(1),
            &mut out,
            &mut err,
            |p| {
                assert_eq!(p, "pw");
                let mut s = SecretBuf::new();
                for b in "päss".bytes() {
                    s.push(b);
                }
                s.pop_char();
                s.push(b'z');
                Ok(s)
            },
        );
        assert_eq!((code, out.as_slice()), (0, "päsz\n".as_bytes()));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn askpass_times_out() {
        let d = tmpdir("timeout");
        let sock = d.join("kg.sock");
        let (tx, _rx) = mpsc::channel();
        let _server = Server::start_at(sock.clone(), tx).unwrap();
        let req = Request::Askpass {
            prompt: "pw".into(),
            command: None,
            session: None,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = askpass_with(
            &sock,
            &req,
            Duration::from_millis(300),
            &mut out,
            &mut err,
            |_| Err(TtyError::NoTty),
        );
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(String::from_utf8_lossy(&err).contains("no answer"));
    }

    #[test]
    fn secret_buf_editing() {
        let mut s = SecretBuf::new();
        for b in "aé".bytes() {
            s.push(b);
        }
        s.pop_char();
        assert_eq!(s.bytes(), b"a");
        s.clear();
        assert!(s.bytes().is_empty());
        s.pop_char();
        for _ in 0..5000 {
            s.push(b'x');
        }
        assert_eq!(s.bytes().len(), 1024);
    }
}
