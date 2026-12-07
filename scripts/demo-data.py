#!/usr/bin/env python3
"""Generate a fictional Claude Code workspace for README screenshots.

    scripts/demo-data.py OUT_DIR [PROJECT_DIR]

Creates OUT_DIR/claude (use as CLAUDE_CONFIG_DIR) and OUT_DIR/state (use as XDG_STATE_HOME):
five fictional sessions, their subagents, a fork, a failed subagent and a plan-limit file source.
With PROJECT_DIR it also creates a small git repository there (committed files plus uncommitted
changes) that the sessions use as their working directory, for the Files panel and the diff tab.
Nothing here comes from real sessions. States follow file modification times, so run the
screenshot right after generating.
"""
import json, os, subprocess, sys, time, uuid, datetime, shutil

out = sys.argv[1]
shutil.rmtree(out, ignore_errors=True)
proj = f"{out}/claude/projects/-home-dev-acme-api"
os.makedirs(proj)
os.makedirs(f"{out}/state/kg")
NOW = time.time()
PROJECT = sys.argv[2] if len(sys.argv) > 2 else None
CWD = PROJECT or "/home/dev/acme-api"
_n = [0]


def make_project(root):
    """A small Rust service as a git repo: one commit plus uncommitted work in progress."""
    shutil.rmtree(root, ignore_errors=True)
    files = {
        "Cargo.toml": '[package]\nname = "acme-api"\nversion = "2.4.0"\nedition = "2021"\n',
        ".gitignore": "target/\n*.log\n",
        "README.md": "# acme-api\n\nInternal REST + websocket API.\n",
        "src/main.rs": "fn main() {\n    acme_api::serve();\n}\n",
        "src/lib.rs": "pub mod http;\npub mod ws;\n\npub fn serve() {}\n",
        "src/http/mod.rs": "pub mod auth;\npub mod routes;\n",
        "src/http/auth.rs": "use jsonwebtoken::{decode, DecodingKey, Validation};\n\npub fn verify_token(req: &Request) -> Result<Claims, AuthError> {\n    let raw = req.bearer().ok_or(AuthError::Missing)?;\n    let key = DecodingKey::from_secret(config().jwt_secret.as_bytes());\n    decode::<Claims>(raw, &key, &Validation::default())\n        .map(|d| d.claims)\n        .map_err(AuthError::from)\n}\n",
        "src/http/routes.rs": "pub fn routes() {}\n",
        "src/ws/mod.rs": "pub mod handshake;\n",
        "src/ws/handshake.rs": "pub fn upgrade(req: Request) -> Result<Socket> {\n    verify_token(&req)?;\n    Ok(Socket::new())\n}\n",
        "tests/auth_it.rs": "#[test]\nfn rejects_expired() {\n    assert!(verify_token(&expired()).is_err());\n}\n",
        "tests/e2e/login.rs": "async fn login_redirects_after_sso() {\n    let page = browser.new_page().await?;\n    page.goto(SSO_URL).await?;\n    sleep(Duration::from_millis(50)).await; // wait for cookie\n    assert_eq!(page.url(), HOME);\n}\n",
        "docs/architecture.md": "# Architecture\n\nHTTP and websocket share one auth layer.\n",
    }
    for rel, body in files.items():
        os.makedirs(os.path.dirname(f"{root}/{rel}") or root, exist_ok=True)
        open(f"{root}/{rel}", "w").write(body)
    git = ["git", "-c", "user.name=Demo", "-c", "user.email=demo@example.com", "-c", "commit.gpgsign=false"]
    for cmd in (["init", "-q", "-b", "main"], ["add", "."], ["commit", "-q", "-m", "Initial commit"]):
        subprocess.run(git + cmd, cwd=root, check=True)
    # work in progress (what the demo sessions are doing)
    def edit(rel, old, new):
        p = f"{root}/{rel}"
        text = open(p).read()
        assert old in text, rel
        open(p, "w").write(text.replace(old, new))
    edit("src/http/auth.rs", "decode::<Claims>(raw, &key, &Validation::default())\n        .map(|d| d.claims)\n        .map_err(AuthError::from)",
         "crate::auth::verify::decode_claims(raw, &key)")
    edit("src/lib.rs", "pub mod http;", "pub mod auth;\npub mod http;")
    edit("tests/auth_it.rs", "verify_token(&expired())", "auth::verify::check(&expired())")
    edit("tests/e2e/login.rs", "sleep(Duration::from_millis(50)).await; // wait for cookie", "page.wait_for_url(HOME).await?;")
    edit("README.md", "Internal REST + websocket API.\n", "Internal REST + websocket API.\n\n## Auth\n\nTokens are verified by `auth::verify`.\n")
    os.makedirs(f"{root}/src/auth", exist_ok=True)
    open(f"{root}/src/auth/mod.rs", "w").write("pub mod verify;\n")
    open(f"{root}/src/auth/verify.rs", "w").write(
        "use jsonwebtoken::{decode, DecodingKey, Validation};\n\n"
        "pub fn decode_claims(raw: &str, key: &DecodingKey) -> Result<Claims, AuthError> {\n"
        "    decode::<Claims>(raw, key, &Validation::default())\n"
        "        .map(|d| d.claims)\n        .map_err(AuthError::from)\n}\n\n"
        "pub fn check(req: &Request) -> Result<Claims, AuthError> {\n"
        "    let raw = req.bearer().ok_or(AuthError::Missing)?;\n"
        "    decode_claims(raw, &key_from_config())\n}\n")


if PROJECT:
    make_project(PROJECT)


def iso(t):
    return datetime.datetime.fromtimestamp(t, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


class Log:
    def __init__(self, path, sid, start, agent=None, model="claude-opus-5-5"):
        self.path, self.sid, self.t, self.agent, self.model = path, sid, start, agent, model
        self.lines, self.last = [], None

    def _base(self, **kw):
        self.t += 3.5
        _n[0] += 1
        d = {"isSidechain": bool(self.agent), "uuid": str(uuid.uuid4()), "timestamp": iso(self.t),
             "cwd": CWD, "sessionId": self.sid, "version": "2.1.337", "gitBranch": "main", **kw}
        if self.agent:
            d["agentId"] = self.agent
        return d

    def user(self, text):
        self.lines.append(self._base(type="user", message={"role": "user", "content": text}))

    def asst(self, blocks, out=400):
        _n[0] += 1
        usage = {"input_tokens": 6, "output_tokens": out, "cache_creation_input_tokens": 2200,
                 "cache_read_input_tokens": 38000 + _n[0] * 120}
        self.lines.append(self._base(type="assistant", message={
            "model": self.model, "id": f"msg_{self.sid[:6]}{_n[0]:05d}", "type": "message", "role": "assistant",
            "content": blocks, "usage": usage}))

    def text(self, t, out=400):
        self.asst([{"type": "text", "text": t}], out)

    def think(self, t):
        self.asst([{"type": "thinking", "thinking": t}], 200)

    def tool(self, name, inp, result=None, err=False):
        tid = "toolu_" + uuid.uuid4().hex[:20]
        self.asst([{"type": "tool_use", "id": tid, "name": name, "input": inp}], 150)
        if result is not None:
            self.t += 1.2
            self.lines.append(self._base(type="user", message={"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": tid, "content": result, "is_error": err}]}))

    def bg(self, name, inp, task_id, result_extra=None):
        """A background Bash command or a Monitor and the tool result that names its task."""
        tid = "toolu_" + uuid.uuid4().hex[:20]
        self.asst([{"type": "tool_use", "id": tid, "name": name, "input": inp}], 150)
        self.t += 1.2
        res = {"backgroundTaskId": task_id, **(result_extra or {})} if name == "Bash" else \
            {"taskId": task_id, "timeoutMs": inp.get("timeout_ms", 3600000), "persistent": False}
        self.lines.append(self._base(type="user", toolUseResult=res, message={"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tid, "content": f"Started {task_id}"}]}))

    def note(self, task_id, status=None, summary=None, event=None):
        """A task notification as Claude Code queues it: status = finished, event = monitor line."""
        x = f"<task-notification>\n<task-id>{task_id}</task-id>\n"
        x += f"<status>{status}</status>\n" if status else ""
        x += f"<summary>{summary}</summary>\n" if summary else ""
        x += f"<event>{event}</event>\n" if event else ""
        self.t += 2
        self.lines.append({"type": "queue-operation", "operation": "enqueue", "timestamp": iso(self.t),
                           "sessionId": self.sid, "content": x + "</task-notification>"})

    def save(self, mtime, title=None):
        with open(self.path, "w") as f:
            if title:
                f.write(json.dumps({"type": "ai-title", "aiTitle": title, "sessionId": self.sid}) + "\n")
            for l in self.lines:
                f.write(json.dumps(l) + "\n")
        os.utime(self.path, (mtime, mtime))


def sub(sid, aid, kind, desc, model, finished, start, build, mtime, meta_extra=None):
    d = f"{proj}/{sid}/subagents"
    os.makedirs(d, exist_ok=True)
    lg = Log(f"{d}/agent-{aid}.jsonl", sid, start, agent=aid, model=model)
    build(lg)
    lg.save(mtime)
    meta = {"agentType": kind, "isBuiltIn": True, "description": desc, "model": model, "finished": finished,
            "spawnDepth": 1, "toolUseId": "toolu_" + aid}
    json.dump(meta, open(f"{d}/agent-{aid}.meta.json", "w"))
    os.utime(f"{d}/agent-{aid}.meta.json", (mtime, mtime))


def sid():
    return str(uuid.uuid4())


# ------------------------------------------------------------------ 1. auth refactor (working)
S1 = sid()
t0 = NOW - 55 * 60
a = Log(f"{proj}/{S1}.jsonl", S1, t0)
a.user("Refactor the auth middleware: move token validation out of the HTTP layer into a reusable "
       "`auth::verify` module, keep behaviour identical, and update the tests.")
a.think("Start by finding every call site of verify_token so I know what the new module has to cover. "
        "The Explore agent can map usages while I read the current implementation.")
a.text("I'll map the current call sites with a subagent while I read the existing implementation.")
a.tool("Grep", {"pattern": "verify_token", "path": "src"},
       "src/http/auth.rs:42:pub fn verify_token(req: &Request) -> Result<Claims, AuthError> {\n"
       "src/http/routes.rs:88:    let claims = verify_token(&req)?;\n"
       "src/http/routes.rs:131:    let claims = verify_token(&req)?;\n"
       "src/ws/handshake.rs:27:    verify_token(&req).map_err(Reject::from)?;\n"
       "tests/auth_it.rs:15:    assert!(verify_token(&expired).is_err());")
a.tool("Read", {"file_path": "src/http/auth.rs"},
       "use jsonwebtoken::{decode, DecodingKey, Validation};\n\npub fn verify_token(req: &Request) -> Result<Claims, AuthError> {\n"
       "    let raw = req.bearer().ok_or(AuthError::Missing)?;\n    let key = DecodingKey::from_secret(config().jwt_secret.as_bytes());\n"
       "    decode::<Claims>(raw, &key, &Validation::default())\n        .map(|d| d.claims)\n        .map_err(AuthError::from)\n}\n"
       + "\n".join(f"// ... {i}" for i in range(40)))
a.text("`verify_token` reads the config secret directly and is used from HTTP routes and the websocket "
       "handshake, so the new module needs to be transport-agnostic. I'll create `src/auth/mod.rs` and "
       "keep a thin wrapper in `http/auth.rs`.")
a.tool("Write", {"file_path": "src/auth/mod.rs", "content": "pub mod verify;\n"}, "File created successfully at: src/auth/mod.rs")
a.tool("Edit", {"file_path": "src/http/auth.rs", "old_string": "decode::<Claims>(raw, &key, &Validation::default())",
                "new_string": "crate::auth::verify::decode_claims(raw, &key)"},
       "The file src/http/auth.rs has been updated.")
a.tool("Bash", {"command": "cargo check --all-targets", "description": "Type-check the workspace"},
       "    Checking acme-api v2.4.0 (/home/dev/acme-api)\nerror[E0432]: unresolved import `crate::auth::verify`\n --> src/http/auth.rs:3:5\n\nerror: could not compile `acme-api` (lib) due to 1 previous error", err=True)
a.text("The module isn't declared in `lib.rs` yet. Adding it, then re-running the check while the test "
       "subagent updates `tests/auth_it.rs`.")
a.tool("Edit", {"file_path": "src/lib.rs", "old_string": "pub mod http;", "new_string": "pub mod auth;\npub mod http;"},
       "The file src/lib.rs has been updated.")
a.tool("Bash", {"command": "cargo check --all-targets", "description": "Type-check the workspace"},
       "    Checking acme-api v2.4.0 (/home/dev/acme-api)\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.82s")
a.text("Compiles. Waiting on the subagents before I run the whole suite.")
a.t = max(a.t, NOW - 150)
# background work: a dev server, a monitor on its log, a finished build and a failed seed
os.makedirs(f"{out}/bg")
def bgfile(name, text, age):
    path = f"{out}/bg/{name}"
    open(path, "w").write(text)
    os.utime(path, (NOW - age, NOW - age))
    return path
a.bg("Bash", {"command": "npm run build:release", "description": "Build release bundle", "run_in_background": True},
     "bbuild00001", {"backgroundOutputPath": bgfile("build.log", "vite v5.4 building for production...\n✓ 412 modules transformed.\ndist/app.js  184.2 kB\n✓ built in 9.31s\n", 900)})
a.note("bbuild00001", "completed", 'Background command "Build release bundle" completed (exit code 0)')
a.bg("Bash", {"command": "npm run db:seed", "description": "Seed the test database", "run_in_background": True},
     "bseed000002", {"backgroundOutputPath": bgfile("seed.log", "seeding users... ok\nseeding sessions...\nError: relation \"sessions\" does not exist\n", 45)})
a.note("bseed000002", "failed", 'Background command "Seed the test database" failed (exit code 1)')
a.bg("Bash", {"command": "npm run dev", "description": "Dev server on :8080", "run_in_background": True},
     "bdev000003", {"backgroundOutputPath": bgfile("dev.log", "> acme-api@2.4.0 dev\n> tsx watch src/server.ts\n\n[12:04:11] listening on http://localhost:8080\n[12:04:19] GET /health 200 2ms\n[12:05:02] GET /v1/users 200 14ms\n[12:05:40] POST /v1/login 200 31ms\n[12:06:13] GET /v1/users/42 200 9ms\n", 6)})
a.bg("Monitor", {"command": "tail -f logs/api.log | grep --line-buffered -E 'ERROR|WARN'",
                 "description": "Watch API errors", "timeout_ms": 3600000}, "mwatch00004")
a.note("mwatch00004", event="WARN token near expiry user=42")
a.note("mwatch00004", event="ERROR db pool exhausted (20/20 in use)")
a.note("mwatch00004", event="WARN slow query 1.8s on sessions")
a.tool("Bash", {"command": "cargo test --lib auth", "description": "Run the auth unit tests"})
a.save(NOW - 1.5, "Refactor auth middleware")

# subagents of session 1
sub(S1, "aexplore0001", "Explore", "Find token validation call sites", "claude-haiku-5-5", False, NOW - 130,
    lambda g: (g.user("Find every place that validates a JWT or reads the Authorization header. Report file:line."),
               g.tool("Grep", {"pattern": "Authorization|bearer\\(", "path": "src"}, "src/http/auth.rs:44\nsrc/ws/handshake.rs:22\nsrc/http/middleware.rs:61"),
               g.tool("Read", {"file_path": "src/ws/handshake.rs"}, "pub fn upgrade(req: Request) -> Result<Socket> {\n    verify_token(&req)?;")),
    NOW - 2.5)
sub(S1, "atests000002", "general-purpose", "Update integration tests for auth::verify", "claude-sonnet-5-5", False, NOW - 90,
    lambda g: (g.user("Port tests/auth_it.rs to the new auth::verify API. Do not change assertions."),
               g.tool("Read", {"file_path": "tests/auth_it.rs"}, "#[test]\nfn rejects_expired() {"),
               g.tool("Edit", {"file_path": "tests/auth_it.rs", "old_string": "verify_token(&expired)", "new_string": "auth::verify::check(&expired)"}, "The file tests/auth_it.rs has been updated.")),
    NOW - 4)
sub(S1, "aplan0000003", "Plan", "Draft migration plan", "claude-opus-5-5", True, NOW - 1500,
    lambda g: (g.user("Plan how to move verification into its own module without breaking callers."),
               g.text("1. Extract decode into auth::verify. 2. Keep a wrapper in http::auth. 3. Migrate ws handshake. 4. Remove wrapper.")),
    NOW - 1300)
sub(S1, "adocs00000004", "general-purpose", "Summarise public API of http::auth", "claude-haiku-5-5", True, NOW - 1700,
    lambda g: (g.user("List the public functions of http::auth."), g.text("verify_token, bearer, AuthError")), NOW - 1600)
sub(S1, "aflaky000005", "general-purpose", "Run e2e suite against staging", "claude-sonnet-5-5", True, NOW - 1900,
    lambda g: (g.user("Run the e2e suite against staging and report failures."),
               g.tool("Bash", {"command": "npm run e2e -- --env staging"}, "Error: ECONNRESET")), NOW - 1850)
# failed notification in the parent log
a2 = open(f"{proj}/{S1}.jsonl").read()
note = ('<task-notification>\n<task-id>aflaky000005</task-id>\n<tool-use-id>toolu_x</tool-use-id>\n<status>failed</status>\n'
        '<summary>Agent "Run e2e suite against staging" failed: staging unreachable</summary>\n</task-notification>')
with open(f"{proj}/{S1}.jsonl", "a") as f:
    f.write(json.dumps({"type": "queue-operation", "operation": "enqueue", "timestamp": iso(NOW - 1840), "sessionId": S1, "content": note}) + "\n")
os.utime(f"{proj}/{S1}.jsonl", (NOW - 1.5, NOW - 1.5))

# ------------------------------------------------------------------ fork of session 1
F1 = sid()
f = Log(f"{proj}/{F1}.jsonl", F1, NOW - 300)
f.user("Side task: why does `login_redirects_after_sso` fail about one run in five?")
f.think("Flaky once in five suggests a race between the SSO callback and the session cookie write.")
f.tool("Grep", {"pattern": "login_redirects_after_sso", "path": "tests"}, "tests/e2e/login.rs:73:async fn login_redirects_after_sso() {")
f.tool("Read", {"file_path": "tests/e2e/login.rs", "offset": 60, "limit": 40}, "    let page = browser.new_page().await?;\n    page.goto(SSO_URL).await?;\n    sleep(Duration::from_millis(50)).await; // wait for cookie\n    assert_eq!(page.url(), HOME);")
f.text("There it is: a fixed 50 ms sleep instead of waiting for the redirect. I'll let a subagent bisect when "
       "it started failing while I rewrite the wait.")
f.tool("Edit", {"file_path": "tests/e2e/login.rs", "old_string": "sleep(Duration::from_millis(50)).await; // wait for cookie",
                "new_string": "page.wait_for_url(HOME).await?;"}, "The file tests/e2e/login.rs has been updated.")
f.save(NOW - 3.0, "Investigate flaky login test")
sub(F1, "abisect000006", "general-purpose", "Bisect when login test started flaking", "claude-sonnet-5-5", False, NOW - 80,
    lambda g: (g.user("Use git bisect to find the first commit where login_redirects_after_sso flakes."),
               g.tool("Bash", {"command": "git bisect start HEAD v2.3.0 && git bisect run ./scripts/flake-check.sh"}, "Bisecting: 12 revisions left to test after this (roughly 4 steps)")),
    NOW - 3.5)
json.dump([{"id": F1, "parent": S1, "task": "Investigate flaky login test", "cwd": CWD,
            "created_ms": int((NOW - 300) * 1000), "state": "working", "updated_ms": int((NOW - 3) * 1000)}],
          open(f"{out}/state/kg/forks.json", "w"))

# ------------------------------------------------------------------ 2. needs input
S2 = sid()
b = Log(f"{proj}/{S2}.jsonl", S2, NOW - 20 * 60)
b.user("The checkout tests are flaky on CI. Find out why and fix it.")
b.text("I'll run the checkout suite repeatedly to reproduce the failure.")
b.tool("Bash", {"command": "cargo test -p checkout -- --test-threads=1 --nocapture", "description": "Run checkout tests serially"})
b.save(NOW - 40, "Fix flaky checkout test")

# ------------------------------------------------------------------ 3. idle (recent)
S3 = sid()
c = Log(f"{proj}/{S3}.jsonl", S3, NOW - 50 * 60)
c.user("Write release notes for v2.4 from the merged PRs since v2.3.")
c.tool("Bash", {"command": "gh pr list --state merged --search 'merged:>2026-11-20' --json title,number"}, '[{"number":412,"title":"Add bulk export endpoint"},{"number":415,"title":"Fix pagination off-by-one"}]')
c.text("Release notes for v2.4 are in `docs/RELEASE_NOTES.md`: 2 features, 5 fixes, no breaking changes.")
c.save(NOW - 150, "Write release notes for v2.4")

# ------------------------------------------------------------------ 4,5 inactive
for title, age, prompt in [("API reference pass", 40 * 60, "Proofread docs/api/*.md and fix broken links."),
                           ("Upgrade tokio to 1.45", 3 * 3600, "Bump tokio and fix any breakage.")]:
    s = sid()
    g = Log(f"{proj}/{s}.jsonl", s, NOW - age - 600)
    g.user(prompt)
    g.text("Done.")
    g.save(NOW - age, title)

# plan-limit input for `kg statusline`
json.dump({"session_id": S1, "model": {"id": "claude-opus-5-5"},
           "rate_limits": {"five_hour": {"used_percentage": 38, "resets_at": int(NOW + 2 * 3600 + 1260)},
                           "seven_day": {"used_percentage": 61, "resets_at": int(NOW + 3 * 86400 + 5400)}}},
          open(f"{out}/statusline.json", "w"))
print(out)
