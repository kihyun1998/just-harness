use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use just_harness::clearing::CLEARED;
use just_harness::compaction::{LEFT_OUT, SUMMARY_PREFIX, SUMMARY_REQUEST};
use just_harness::memory::memory_dir;
use serde_json::{Value, json};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Piped {
    bytes: Vec<u8>,
    closed: bool,
}

#[derive(Clone, Default)]
struct Output(Arc<(Mutex<Piped>, Condvar)>);

impl Output {
    fn read_from(mut pipe: impl Read + Send + 'static) -> Self {
        let output = Output::default();
        let shared = output.0.clone();
        std::thread::spawn(move || {
            let mut chunk = [0; 8192];
            loop {
                let n = pipe.read(&mut chunk).unwrap_or(0);
                let (lock, changed) = &*shared;
                let mut state = lock.lock().unwrap();
                if n == 0 {
                    state.closed = true;
                    changed.notify_all();
                    return;
                }
                state.bytes.extend_from_slice(&chunk[..n]);
                changed.notify_all();
            }
        });
        output
    }

    fn closed(&self) {
        let (lock, changed) = &*self.0;
        let state = lock.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, WAIT, |state| !state.closed)
            .unwrap();
        assert!(state.closed, "a pipe stayed open after the REPL exited");
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.0.lock().unwrap().bytes).into_owned()
    }

    fn find(&self, from: usize, needle: &str, wait: Duration) -> Option<usize> {
        let deadline = Instant::now() + wait;
        let (lock, changed) = &*self.0;
        let mut state = lock.lock().unwrap();
        loop {
            if let Some(at) = state.bytes[from.min(state.bytes.len())..]
                .windows(needle.len())
                .position(|w| w == needle.as_bytes())
            {
                return Some(from + at + needle.len());
            }
            let now = Instant::now();
            if state.closed || now >= deadline {
                return None;
            }
            state = changed.wait_timeout(state, deadline - now).unwrap().0;
        }
    }
}

struct Fake {
    child: Child,
    out: Output,
    port: u16,
    log: PathBuf,
}

impl Fake {
    fn start(dir: &Path, flags: &[&str]) -> Fake {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fake_api.py");
        let log = dir.join("requests.jsonl");
        let mut child = Command::new("python3")
            .arg(&script)
            .args(["--port", "0", "--log"])
            .arg(&log)
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| {
                panic!(
                    "python3 could not be started ({e}): these tests run {} with it, so install python3",
                    script.display()
                )
            });
        let out = Output::read_from(child.stdout.take().unwrap());
        let err = Output::read_from(child.stderr.take().unwrap());
        out.find(0, "\n", WAIT);
        let first = out.text();
        let port = first
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("listening on 127.0.0.1:"))
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| {
                err.closed();
                panic!(
                    "the fake API did not say its port: {first:?}; stderr:\n{}",
                    err.text()
                )
            });
        Fake {
            child,
            out,
            port,
            log,
        }
    }

    fn released(&self) -> usize {
        self.out.text().matches("released").count()
    }

    fn reply_to(&self, messages: Value) -> String {
        let body = json!({ "messages": messages }).to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            stream,
            "POST /v1/messages HTTP/1.0\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct World {
    dir: TempDir,
    home: PathBuf,
    project: PathBuf,
    fake: Fake,
}

impl World {
    fn new() -> World {
        World::with_fake(&[])
    }

    fn with_fake(flags: &[&str]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&project).unwrap();
        let fake = Fake::start(&root, flags);
        World {
            dir,
            home,
            project,
            fake,
        }
    }

    fn restart_fake(&mut self, flags: &[&str]) {
        let root = self.dir.path().canonicalize().unwrap();
        self.fake = Fake::start(&root, flags);
    }

    fn folder(&self, name: &str) -> PathBuf {
        let path = self.dir.path().canonicalize().unwrap().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn repl(&self, args: &[&str]) -> Repl {
        self.repl_in(&self.project, args)
    }

    fn repl_in(&self, cwd: &Path, args: &[&str]) -> Repl {
        let mut child = Command::new(env!("CARGO_BIN_EXE_just-harness"))
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("ANTHROPIC_API_KEY", "sk-ant-fake")
            .env(
                "ANTHROPIC_BASE_URL",
                format!("http://127.0.0.1:{}", self.fake.port),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Repl {
            stdin: child.stdin.take(),
            out: Output::read_from(child.stdout.take().unwrap()),
            err: Output::read_from(child.stderr.take().unwrap()),
            child,
            at: 0,
        }
    }

    fn requests(&self) -> Vec<Value> {
        let Ok(log) = std::fs::read_to_string(&self.fake.log) else {
            return Vec::new();
        };
        log.split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["body"].clone())
            .collect()
    }

    fn await_requests(&self, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + WAIT;
        loop {
            let requests = self.requests();
            if requests.len() >= count {
                return requests;
            }
            assert!(
                Instant::now() < deadline,
                "{} of {count} requests came",
                requests.len()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn session_files(&self) -> Vec<PathBuf> {
        let root = self.home.join(".just-harness/sessions");
        let Ok(folders) = std::fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = folders
            .flatten()
            .flat_map(|folder| std::fs::read_dir(folder.path()).unwrap().flatten())
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        files
    }

    fn session_file(&self) -> PathBuf {
        let files = self.session_files();
        assert_eq!(files.len(), 1, "session files: {files:?}");
        files[0].clone()
    }
}

struct Repl {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Output,
    err: Output,
    at: usize,
}

struct Ended {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Repl {
    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn expect(&mut self, needle: &str) -> String {
        let Some(end) = self.out.find(self.at, needle, WAIT) else {
            panic!(
                "waited for {needle:?}; stdout after the last match:\n{}\nstderr:\n{}",
                &self.out.text()[self.at.min(self.out.text().len())..],
                self.err.text()
            );
        };
        let text = self.out.text();
        let seen = text.get(self.at..end).unwrap_or(&text[..]).to_string();
        self.at = end;
        seen
    }

    fn prompt(&mut self) -> String {
        self.expect("\n> ")
    }

    fn sigint(&self) {
        // SAFETY: `kill` takes a process id and a signal number and touches
        // no memory of this process.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGINT);
        }
    }

    // tokio's `ctrl_c` listener subscribes at the signal's current version
    // (`watch::Sender::subscribe`, tokio 1.54.1), so a SIGINT that lands
    // before the REPL makes its next listener is not seen: send until it is.
    fn sigint_until<T>(
        &mut self,
        mut landed: impl FnMut(&mut Repl, Duration) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            self.sigint();
            if let Some(found) = landed(self, Duration::from_secs(2)) {
                return Some(found);
            }
        }
        None
    }

    fn interrupt(&mut self, needle: &str) -> String {
        self.sigint_until(|repl, wait| repl.out.find(repl.at, needle, wait));
        self.expect(needle)
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn finish(mut self) -> Ended {
        self.stdin.take();
        self.wait()
    }

    fn wait(&mut self) -> Ended {
        let Some(status) = self.exited_within(WAIT) else {
            panic!("the REPL did not exit; stdout:\n{}", self.out.text());
        };
        self.out.closed();
        self.err.closed();
        Ended {
            status,
            stdout: self.out.text(),
            stderr: self.err.text(),
        }
    }
}

impl Repl {
    fn exited_within(&mut self, wait: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Repl {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn session(world: &World, args: &[&str], lines: &[&str]) -> Ended {
    let mut repl = world.repl(args);
    for line in lines {
        repl.prompt();
        repl.send(line);
    }
    repl.prompt();
    let ended = repl.finish();
    assert!(ended.status.success(), "stderr: {}", ended.stderr);
    ended
}

fn texts(message: &Value) -> Vec<String> {
    match &message["content"] {
        Value::String(text) => vec![text.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .map(|b| b["text"].as_str().unwrap().to_string())
            .collect(),
        _ => Vec::new(),
    }
}

fn message_texts(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| texts(m).join("\n"))
        .collect()
}

fn last_text(request: &Value) -> String {
    message_texts(request).last().cloned().unwrap_or_default()
}

fn is_summary_request(request: &Value) -> bool {
    last_text(request).ends_with(SUMMARY_REQUEST)
}

fn tool_results(request: &Value) -> Vec<Value> {
    request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn result_text(result: &Value) -> String {
    match &result["content"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn records(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn records_of(path: &Path, kind: &str) -> Vec<Value> {
    records(path)
        .into_iter()
        .filter(|r| r["type"] == kind)
        .collect()
}

fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

#[track_caller]
fn assert_says(text: &str, words: &str) {
    assert!(text.contains(words), "{words:?} is not in:\n{text}");
}

#[track_caller]
fn assert_never_says(text: &str, words: &str) {
    assert!(
        !text.contains(words),
        "{words:?} is in:
{text}"
    );
}

#[test]
fn the_fake_api_takes_a_call_as_answered_when_a_system_entry_follows_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start(dir.path(), &[]);

    let reply = fake.reply_to(json!([
        {"role": "user", "content": "read a.txt"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "text"}
        ]},
        {"role": "system", "content": "<total_tokens>1000 tokens left</total_tokens>"}
    ]));

    assert_says(&reply, r#""text": "done""#);
    assert_never_says(&reply, "tool_use");
}

#[test]
fn the_fake_api_answers_a_new_line_merged_after_the_results_of_the_last_turn() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start(dir.path(), &[]);

    let reply = fake.reply_to(json!([
        {"role": "user", "content": "read a.txt"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "text"},
            {"type": "text", "text": "read b.txt"}
        ]}
    ]));

    assert_says(&reply, r#""type": "tool_use""#);
    assert_says(&reply, "b.txt");
}

#[test]
fn the_fake_api_reports_a_summary_after_an_answered_turn_without_the_result_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::start(dir.path(), &[]);

    let reply = fake.reply_to(json!([
        {"role": "user", "content": "read a.txt long"},
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "text"}
        ]},
        {"role": "assistant", "content": "done"},
        {"role": "user", "content": SUMMARY_REQUEST}
    ]));

    assert_says(&reply, "<summary>");
    assert_says(&reply, r#""input_tokens": 30000"#);
}

#[test]
fn a_call_answered_y_runs() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt");
    let shown = repl.expect("allow? ");
    assert!(shown.contains("written"), "{shown}");
    repl.send("y");
    repl.expect("done");
    repl.prompt();
    assert!(repl.finish().status.success());

    assert_eq!(
        std::fs::read_to_string(world.project.join("notes.txt")).unwrap(),
        "written\n"
    );
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_results(&requests[1]);
    assert_eq!(results.len(), 1);
    assert_ne!(results[0]["is_error"], true, "{}", results[0]);
}

#[test]
fn a_call_answered_n_with_a_reason_is_refused_with_it() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt");
    repl.expect("allow? ");
    repl.send("n not that file");
    repl.expect("done");
    repl.prompt();
    repl.finish();

    assert!(!world.project.join("notes.txt").exists());
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_results(&requests[1]);
    assert_eq!(results[0]["is_error"], true);
    assert_eq!(
        result_text(&results[0]),
        "The user denied this call. Reason: not that file"
    );
}

#[test]
fn a_call_answered_a_is_allowed_for_the_rest_of_the_session() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt");
    repl.expect("allow? ");
    repl.send("a");
    repl.prompt();
    std::fs::remove_file(world.project.join("notes.txt")).unwrap();
    repl.send("write notes.txt");
    let second = repl.prompt();
    repl.finish();

    assert!(second.contains("(allowed for this session)"), "{second}");
    assert!(!second.contains("allow? "), "{second}");
    assert!(world.project.join("notes.txt").exists());
    assert_eq!(world.requests().len(), 4);
}

#[test]
fn a_call_answered_q_ends_the_turn_without_running() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt");
    repl.expect("allow? ");
    repl.send("q");
    let end = repl.prompt();
    repl.finish();

    assert!(end.contains("[stopped by you after 2 requests]"), "{end}");
    assert!(!end.contains("allow? "), "{end}");
    assert!(!world.project.join("notes.txt").exists());
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        result_text(&tool_results(&requests[1])[0]),
        "Not run: the user stopped the turn."
    );
}

#[test]
fn lines_typed_before_the_question_do_not_answer_it() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt\ny");
    let shown = repl.expect("allow? ");
    assert!(
        shown.contains("[1 line(s) typed ahead were dropped]"),
        "{shown}"
    );
    repl.send("n");
    repl.prompt();
    repl.finish();

    assert!(!world.project.join("notes.txt").exists());
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        result_text(&tool_results(&requests[1])[0]),
        "The user denied this call."
    );
}

#[test]
fn control_characters_from_the_model_and_tools_are_shown_replaced() {
    let world = World::new();
    std::fs::write(world.project.join("evil.txt"), "a\x1b[2Jb\u{202e}c\n").unwrap();
    let ended = session(&world, &[], &["ctrl", "read evil.txt"]);

    assert_says(
        &ended.stdout,
        "red \u{FFFD}[31mtext\u{FFFD}[0m, bell \u{FFFD}, \u{FFFD}right-to-left\u{FFFD}, \
             zero\u{FFFD}width, tab\tand newline\nend",
    );
    assert_says(&ended.stdout, "a\u{FFFD}[2Jb\u{FFFD}c");
    for c in ['\x1b', '\x07', '\u{202e}', '\u{202c}', '\u{200b}'] {
        assert_never_says(&ended.stdout, &c.to_string());
    }
}

#[test]
fn control_characters_in_an_approval_preview_are_shown_replaced() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write a\x1b[2Jb\u{202e}c.txt");
    let shown = repl.expect("allow? ");
    repl.send("n");
    repl.prompt();
    assert!(repl.finish().status.success());

    assert_says(&shown, "\n  a\u{FFFD}[2Jb\u{FFFD}c.txt\n  (new file)\n");
    for c in ['\x1b', '\u{202e}'] {
        assert_never_says(&shown, &c.to_string());
    }
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    let call = &requests[1]["messages"][1]["content"][0];
    assert_eq!(call["input"]["path"], "a\x1b[2Jb\u{202e}c.txt");
}

#[test]
fn a_new_session_is_saved_from_its_first_message() {
    let world = World::new();
    session(&world, &[], &[]);
    assert!(world.session_files().is_empty());

    session(&world, &[], &["hello"]);
    let file = world.session_file();
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    for folder in file.ancestors().skip(1).take(3) {
        assert_eq!(
            folder.metadata().unwrap().permissions().mode() & 0o777,
            0o700,
            "{}",
            folder.display()
        );
    }
    let records = records(&file);
    assert_eq!(records[0]["type"], "session");
    assert_eq!(records[0]["cwd"], world.project.display().to_string());
    assert_eq!(records[1]["type"], "prompt");
    let messages: Vec<Vec<String>> = records_of(&file, "message")
        .iter()
        .map(|r| texts(&r["message"]))
        .collect();
    assert_eq!(messages, [vec!["hello"], vec!["ok"]]);
}

#[test]
fn continue_sends_the_earlier_messages() {
    let world = World::new();
    session(&world, &[], &["hello"]);
    let ended = session(&world, &["--continue"], &["again"]);

    assert_says(&ended.stdout, "resumed with 2 message(s)");
    let requests = world.requests();
    assert_eq!(message_texts(&requests[1]), ["hello", "ok", "again"]);
    assert_eq!(requests[0]["system"], requests[1]["system"]);
}

#[test]
fn a_file_changed_since_it_was_read_is_still_refused_after_a_resume_and_a_compaction() {
    let world = World::new();
    let file = world.project.join("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    session(&world, &[], &["read a.txt"]);
    std::fs::write(&file, "changed\n").unwrap();

    let mut repl = world.repl(&["--continue"]);
    repl.prompt();
    repl.send("big");
    repl.prompt();
    repl.send("write a.txt");
    repl.expect("allow? ");
    repl.send("y");
    repl.expect("done");
    repl.prompt();
    assert!(repl.finish().status.success());

    let requests = world.requests();
    assert!(requests.iter().any(is_summary_request));
    let results = tool_results(requests.last().unwrap());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["is_error"], true, "{}", results[0]);
    assert_says(
        &result_text(&results[0]),
        "a.txt: modified since it was read",
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed\n");
    let seen = records_of(&world.session_file(), "seen");
    assert_eq!(seen[0]["path"], file.to_str().unwrap());
}

#[test]
fn a_compaction_forgets_a_read_that_read_file_cut_short() {
    let world = World::new();
    let file = world.project.join("a.txt");
    let long: String = (1..=2001).map(|i| format!("{i}\n")).collect();
    std::fs::write(&file, long).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();

    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("read a.txt");
    repl.prompt();
    std::fs::write(&file, "changed\n").unwrap();
    repl.send("big");
    repl.prompt();
    repl.send("write a.txt");
    repl.expect("allow? ");
    repl.send("y");
    repl.expect("done");
    repl.prompt();
    assert!(repl.finish().status.success());

    let requests = world.requests();
    assert!(requests.iter().any(is_summary_request));
    let results = tool_results(requests.last().unwrap());
    assert_eq!(results.len(), 1);
    assert_says(&result_text(&results[0]), "Overwrote a.txt");
    let seen = records_of(&world.session_file(), "seen");
    assert_eq!(seen[0]["cut"], true);
}

const KEPT_PROMPT_NOTICE: &str = "[this session keeps the system prompt and tools it started with; this build's take effect after the next compaction]";

#[test]
fn a_resumed_session_sends_its_recorded_prompt_until_a_compaction() {
    let world = World::new();
    session(&world, &[], &["hello"]);
    let file = world.session_file();
    let recorded = "the system prompt this session recorded";
    let lines: Vec<String> = records(&file)
        .into_iter()
        .map(|mut record| {
            if record["type"] == "prompt" {
                record["system"][0]["text"] = recorded.into();
            }
            format!("{record}\n")
        })
        .collect();
    std::fs::write(&file, lines.concat()).unwrap();

    let resumed = session(&world, &["--continue"], &["big", "next"]);
    assert_says(&resumed.stdout, KEPT_PROMPT_NOTICE);
    let requests = world.requests();
    assert_eq!(requests.len(), 4);
    let current = &requests[0]["system"];
    assert_ne!(current[0]["text"], recorded);
    assert_eq!(requests[1]["system"][0]["text"], recorded);
    assert!(is_summary_request(&requests[2]));
    assert_eq!(requests[2]["system"][0]["text"], recorded);
    assert_eq!(&requests[3]["system"], current);
    let prompts = records_of(&file, "prompt");
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[1]["system"][0]["text"], current[0]["text"]);
}

#[test]
fn continue_with_no_session_for_the_folder_is_refused() {
    let world = World::new();
    let ended = world.repl(&["--continue"]).finish();

    assert_eq!(ended.status.code(), Some(1));
    assert_says(&ended.stderr, "no session to continue for this folder");
    assert!(world.requests().is_empty());
}

#[test]
fn resume_finds_a_session_by_id_and_by_path() {
    let world = World::new();
    let first = session(&world, &[], &["hello"]);
    let id = first
        .stdout
        .split("session ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
        .to_string();

    let by_id = session(&world, &["--resume", &id], &["second"]);
    assert_never_says(&by_id.stdout, KEPT_PROMPT_NOTICE);
    assert_says(
        &by_id.stdout,
        &format!("session {id} resumed with 2 message(s)"),
    );
    let path = world.session_file().display().to_string();
    let by_path = session(&world, &["--resume", &path], &["third"]);
    assert_says(
        &by_path.stdout,
        &format!("session {id} resumed with 4 message(s)"),
    );
    let requests = world.requests();
    assert_eq!(
        message_texts(&requests[2]),
        ["hello", "ok", "second", "ok", "third"]
    );
}

#[test]
fn a_session_another_repl_holds_is_refused_and_left_as_it_was() {
    let world = World::new();
    let mut first = world.repl(&[]);
    first.prompt();
    first.send("write notes.txt");
    first.expect("allow? ");
    let file = world.session_file();
    let before = std::fs::read(&file).unwrap();

    let path = file.display().to_string();
    for args in [vec!["--continue"], vec!["--resume", &path]] {
        let ended = world.repl(&args).finish();
        assert_eq!(ended.status.code(), Some(1), "{args:?}");
        assert_says(
            &ended.stderr,
            &format!("{path}: another REPL is running this session"),
        );
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);

    first.send("y");
    first.expect("done");
    first.prompt();
    assert!(first.finish().status.success());
    assert_eq!(world.requests().len(), 2);
}

#[test]
fn a_session_ended_during_a_tool_call_resumes_with_the_call_answered() {
    let world = World::new();
    let mut first = world.repl(&[]);
    first.prompt();
    first.send("write notes.txt");
    first.expect("allow? ");
    first.kill();

    let ended = session(&world, &["--continue"], &["hello"]);
    assert_says(
        &ended.stdout,
        "[the session ended during a tool call; it is answered as having no result]",
    );
    assert_says(&ended.stdout, "resumed with 3 message(s)");
    assert!(!world.project.join("notes.txt").exists());
    let requests = world.requests();
    let messages = requests[1]["messages"].as_array().unwrap();
    let call = &messages[1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap()["id"];
    let result = &messages[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(&result["tool_use_id"], call);
    assert_eq!(result["is_error"], true);
    assert_eq!(last_text(&requests[1]), "hello");
}

#[test]
fn a_session_with_an_unanswered_call_inside_is_cut_there() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write notes.txt");
    repl.expect("allow? ");
    repl.send("y");
    repl.prompt();
    repl.send("hello");
    repl.prompt();
    repl.finish();
    let file = world.session_file();
    let kept: Vec<String> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .filter(|line| !line.contains("\"tool_result\""))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&file, kept.concat()).unwrap();

    let ended = session(&world, &["--continue"], &["next"]);
    assert_says(
        &ended.stdout,
        "[a tool call at message 2 has no recorded result; the history is cut there]",
    );
    assert_says(&ended.stdout, "resumed with 1 message(s)");
    let requests = world.requests();
    assert_eq!(
        message_texts(requests.last().unwrap()),
        ["write notes.txt", "next"]
    );
    let drops = records_of(&file, "drop");
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0]["keep"], 1);
}

#[test]
fn a_new_session_starts_with_the_instruction_files_and_the_memory_index() {
    let world = World::new();
    std::fs::create_dir_all(world.home.join(".just-harness")).unwrap();
    std::fs::write(world.home.join(".just-harness/CLAUDE.md"), "user rule\n").unwrap();
    std::fs::write(world.project.join("AGENTS.md"), "project rule\n").unwrap();
    let memory = memory_dir(&world.home, &world.project);
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(memory.join("MEMORY.md"), "- remembered\n").unwrap();

    let ended = session(&world, &[], &["hello", "again"]);
    assert_says(
        &ended.stdout,
        &format!("[loaded {}]", world.project.join("AGENTS.md").display()),
    );
    let requests = world.requests();
    let first = message_texts(&requests[0]);
    assert_eq!(first.len(), 2);
    assert!(first[0].starts_with("<project-context>"), "{}", first[0]);
    let user = first[0].find("user rule").unwrap();
    let project = first[0].find("project rule").unwrap();
    let index = first[0].find("- remembered").unwrap();
    assert!(user < project && project < index, "{}", first[0]);
    assert_eq!(first[1], "hello");
    assert!(
        requests[0]["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&memory.display().to_string())
    );
    assert_eq!(
        count(&message_texts(&requests[1]).join("\n"), "<project-context>"),
        1
    );
    let file = world.session_file();
    let contexts = records_of(&file, "context");
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0]["files"].as_array().unwrap().len(), 3);
}

#[test]
fn a_resume_sends_the_instruction_files_that_changed_once() {
    let world = World::new();
    let agents = world.project.join("AGENTS.md");
    std::fs::write(&agents, "version one\n").unwrap();
    session(&world, &[], &["hello"]);
    let file = world.session_file();

    session(&world, &["--continue"], &["same"]);
    let unchanged = world.requests();
    assert_eq!(
        count(&message_texts(&unchanged[1]).join("\n"), "<project-context"),
        1
    );
    assert_eq!(records_of(&file, "context").len(), 1);

    std::fs::write(&agents, "version two\n").unwrap();
    let ended = session(&world, &["--continue"], &["changed", "after"]);
    assert_says(&ended.stdout, &format!("[loaded {}]", agents.display()));
    let requests = world.requests();
    let changed = message_texts(&requests[2]);
    let update = &changed[changed.len() - 2];
    assert!(update.starts_with("<project-context-update>"), "{update}");
    assert!(update.contains("version two"), "{update}");
    assert_eq!(
        count(
            &message_texts(&requests[3]).join("\n"),
            "<project-context-update>"
        ),
        1
    );
    assert_eq!(records_of(&file, "context").len(), 2);

    std::fs::remove_file(&agents).unwrap();
    let ended = session(&world, &["--continue"], &["gone"]);
    assert_says(
        &ended.stdout,
        &format!("[no longer present {}]", agents.display()),
    );
    let gone = message_texts(world.requests().last().unwrap());
    assert!(
        gone[gone.len() - 2].contains("Instructions no longer present"),
        "{}",
        gone[gone.len() - 2]
    );
}

#[test]
fn a_session_resumed_in_another_folder_tells_the_model_once() {
    let world = World::new();
    session(&world, &[], &["hello"]);
    let path = world.session_file().display().to_string();
    let other = world.folder("other");

    let mut repl = world.repl_in(&other, &["--resume", &path]);
    let opened = repl.prompt();
    assert!(
        opened.contains(&format!(
            "[this session ran in {}; tools now work in {}, and the model is told so]",
            world.project.display(),
            other.display()
        )),
        "{opened}"
    );
    repl.send("next");
    repl.prompt();
    repl.send("more");
    repl.prompt();
    repl.finish();
    let mut repl = world.repl_in(&other, &["--continue"]);
    let opened = repl.prompt();
    assert!(!opened.contains("[this session ran in"), "{opened}");
    repl.send("again");
    repl.prompt();
    repl.finish();

    let requests = world.requests();
    let moved = message_texts(&requests[1]);
    let note = &moved[moved.len() - 2];
    assert!(note.starts_with("<working-folder>"), "{note}");
    assert!(
        note.contains(&format!("the working folder {}", other.display())),
        "{note}"
    );
    assert!(
        note.contains(&memory_dir(&world.home, &other).display().to_string()),
        "{note}"
    );
    for later in &requests[2..] {
        assert_eq!(
            count(&message_texts(later).join("\n"), "<working-folder>"),
            1
        );
    }
    assert_eq!(requests.len(), 4);
    let cwds = records_of(&world.session_file(), "cwd");
    assert_eq!(cwds.len(), 1);
    assert_eq!(cwds[0]["cwd"], other.display().to_string());
}

#[test]
fn old_tool_results_are_cleared_at_the_start_of_the_next_turn() {
    let world = World::new();
    let line = format!("{}\n", "x".repeat(99));
    std::fs::write(world.project.join("a.txt"), line.repeat(420)).unwrap();
    for name in ["b.txt", "c.txt", "d.txt"] {
        std::fs::write(world.project.join(name), "small\n").unwrap();
    }
    let ended = session(
        &world,
        &[],
        &[
            "read a.txt",
            "read b.txt",
            "read c.txt",
            "read d.txt mid",
            "hello",
        ],
    );

    assert_says(&ended.stdout, "[cleared 1 old tool result(s), ");
    let requests = world.requests();
    assert_eq!(requests.len(), 9);
    let before = &requests[7]["messages"];
    let cleared = &requests[8]["messages"];
    assert_ne!(result_text(&before[2]["content"][0]), CLEARED);
    assert_eq!(result_text(&cleared[2]["content"][0]), CLEARED);
    assert_ne!(result_text(&cleared[6]["content"][0]), CLEARED);
    let file = world.session_file();
    assert_eq!(records_of(&file, "clear").len(), 1);

    session(&world, &["--continue"], &["again"]);
    let resumed = &world.requests()[9]["messages"];
    let sent = cleared.as_array().unwrap();
    assert_eq!(resumed.as_array().unwrap()[..sent.len()], sent[..]);
}

#[test]
fn a_big_turn_is_compacted_before_the_next_line() {
    let world = World::new();
    let agents = world.project.join("AGENTS.md");
    std::fs::write(&agents, "version one\n").unwrap();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("big");
    repl.prompt();
    std::fs::write(&agents, "version two\n").unwrap();
    repl.send("hello");
    let compacted = repl.prompt();
    repl.finish();

    assert!(
        compacted.contains("[compacting 3 message(s), about 95010 tokens, into a summary]"),
        "{compacted}"
    );
    assert!(
        compacted.contains("[compacted into a summary of "),
        "{compacted}"
    );
    let requests = world.requests();
    assert_eq!(requests.len(), 3);
    assert!(is_summary_request(&requests[1]));
    let asked = requests[1]["messages"].as_array().unwrap();
    assert_eq!(asked.len(), 4);
    assert_eq!(asked[..2], requests[0]["messages"].as_array().unwrap()[..]);
    for field in ["system", "tools", "model", "max_tokens"] {
        assert_eq!(requests[1][field], requests[0][field], "{field}");
    }
    let after = message_texts(&requests[2]);
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(
        after[0].starts_with(SUMMARY_PREFIX) && after[0].contains("SUMMARY OF WORK"),
        "{}",
        after[0]
    );
    assert!(after[1].starts_with("<project-context>"), "{}", after[1]);
    assert!(after[1].contains("version two"), "{}", after[1]);
    assert_eq!(after[2], "hello");
    let file = world.session_file();
    assert_eq!(records_of(&file, "compact").len(), 1);

    session(&world, &["--continue"], &["again"]);
    let resumed = &world.requests()[3]["messages"];
    let sent = requests[2]["messages"].as_array().unwrap();
    assert_eq!(resumed.as_array().unwrap()[..sent.len()], sent[..]);
}

#[test]
fn recent_files_come_back_after_a_compaction_and_only_then() {
    let world = World::new();
    std::fs::write(world.project.join("a.txt"), "alpha contents\n").unwrap();
    let ended = session(&world, &[], &["read a.txt big", "hello", "next"]);

    assert_says(
        &ended.stdout,
        &format!("[put back {}]", world.project.join("a.txt").display()),
    );
    let requests = world.requests();
    assert_eq!(requests.len(), 5);
    let recent = |request: &Value| count(&message_texts(request).join("\n"), "<recent-files>");
    assert_eq!(recent(&requests[1]), 0);
    assert!(is_summary_request(&requests[2]));
    let after = message_texts(&requests[3]);
    let carried = after
        .iter()
        .find(|t| t.starts_with("<recent-files>"))
        .unwrap();
    assert!(carried.contains("alpha contents"), "{carried}");
    assert_eq!(recent(&requests[4]), 1);
}

#[test]
fn compaction_stops_after_three_failed_summaries_and_says_so_once() {
    let world = World::new();
    let line = "big sumfail";
    let ended = session(&world, &[], &[line; 6]);

    assert_eq!(
        count(&ended.stdout, "[compaction failed"),
        3,
        "{}",
        ended.stdout
    );
    assert_eq!(
        count(
            &ended.stdout,
            "[automatic compaction stopped: 3 attempts in a row made no room"
        ),
        1,
        "{}",
        ended.stdout
    );
    let summaries = world
        .requests()
        .iter()
        .filter(|r| is_summary_request(r))
        .count();
    assert_eq!(summaries, 3);
}

#[test]
fn compaction_stops_after_three_summaries_stopped_at_a_tool_call() {
    let world = World::new();
    let ended = session(&world, &[], &["big sumtool"; 6]);

    assert_eq!(
        count(
            &ended.stdout,
            "[compaction gave no summary (stop reason Some(ToolUse)); the conversation is kept whole]"
        ),
        3,
        "{}",
        ended.stdout
    );
    assert_eq!(
        count(&ended.stdout, "[automatic compaction stopped"),
        1,
        "{}",
        ended.stdout
    );
    let summaries = world
        .requests()
        .iter()
        .filter(|r| is_summary_request(r))
        .count();
    assert_eq!(summaries, 3);
    assert!(records_of(&world.session_file(), "compact").is_empty());
}

#[test]
fn a_small_turn_after_the_stop_lets_compaction_start_again() {
    let world = World::new();
    let ended = session(
        &world,
        &[],
        &["big", "big", "big", "big", "hello", "big", "next"],
    );

    assert_eq!(
        count(&ended.stdout, "[compacted into a summary"),
        4,
        "{}",
        ended.stdout
    );
    assert_eq!(
        count(&ended.stdout, "[automatic compaction stopped"),
        1,
        "{}",
        ended.stdout
    );
    let requests = world.requests();
    assert!(is_summary_request(&requests[requests.len() - 2]));
    assert_eq!(last_text(requests.last().unwrap()), "next");
}

#[test]
fn compaction_stops_after_three_summaries_that_made_no_room() {
    let world = World::new();
    let ended = session(&world, &[], &["big"; 6]);

    assert_eq!(
        count(&ended.stdout, "[compacted into a summary"),
        3,
        "{}",
        ended.stdout
    );
    assert_eq!(
        count(&ended.stdout, "[automatic compaction stopped"),
        1,
        "{}",
        ended.stdout
    );
    let summaries = world
        .requests()
        .iter()
        .filter(|r| is_summary_request(r))
        .count();
    assert_eq!(summaries, 3);
}

#[test]
fn a_summary_whose_next_request_is_small_keeps_compaction_going() {
    let world = World::new();
    std::fs::write(world.project.join("a.txt"), "alpha\n").unwrap();
    let ended = session(&world, &[], &["read a.txt long"; 6]);

    assert_eq!(
        count(&ended.stdout, "[compacted into a summary"),
        5,
        "{}",
        ended.stdout
    );
    assert_never_says(&ended.stdout, "[automatic compaction stopped");
}

#[test]
fn a_line_refused_as_too_long_is_sent_again_once_after_a_compaction() {
    let world = World::with_fake(&["--limit", "30000"]);
    let ended = session(&world, &[], &["huge", "hello"]);

    assert_says(
        &ended.stdout,
        "[the API refused the request as too long; trying to compact]",
    );
    assert_never_says(&ended.stdout, "[your line was not sent]");
    assert_never_says(&ended.stdout, "[error");
    assert_says(
        &ended.stdout,
        "[too long still; asking for a summary of nothing, so the conversation is lost]",
    );
    let requests = world.requests();
    let sent: Vec<&Value> = requests
        .iter()
        .filter(|r| last_text(r) == "hello")
        .collect();
    assert_eq!(sent.len(), 2);
    let after = message_texts(sent[1]);
    assert!(after[0].starts_with(SUMMARY_PREFIX), "{after:?}");
    assert_eq!(after.last().unwrap(), "hello");
}

#[test]
fn a_summary_request_still_too_long_leaves_the_oldest_messages_out() {
    let mut world = World::new();
    std::fs::write(world.project.join("AGENTS.md"), "the rules\n").unwrap();
    let part = "x".repeat(9_000);
    let lines: Vec<String> = (1..=4).map(|n| format!("{n} {part}")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    session(&world, &[], &lines);
    world.restart_fake(&["--limit", "30000"]);
    let ended = session(&world, &["--continue"], &["hello"]);

    assert_says(
        &ended.stdout,
        "[too long still; the oldest messages are left out of the summary]",
    );
    assert_never_says(
        &ended.stdout,
        "[too long still; asking for a summary of nothing",
    );
    let requests = world.requests();
    let summaries: Vec<&Value> = requests.iter().filter(|r| is_summary_request(r)).collect();
    assert_eq!(summaries.len(), 2);
    let first = message_texts(summaries[0]);
    assert!(first[0].starts_with("1 "), "{first:?}");
    assert!(
        !first.iter().any(|t| t.starts_with("<project-context")),
        "{first:?}"
    );
    let second = message_texts(summaries[1]);
    assert_eq!(second[0], LEFT_OUT);
    assert!(!second.iter().any(|t| t.starts_with("1 ")), "{second:?}");
    assert!(second.iter().any(|t| t.starts_with("4 ")), "{second:?}");
    let last = message_texts(requests.last().unwrap());
    assert!(last[0].starts_with(SUMMARY_PREFIX), "{last:?}");
    assert_eq!(last.last().unwrap(), "hello");
}

#[test]
fn a_compaction_refused_to_the_last_resort_keeps_the_conversation() {
    let mut world = World::new();
    session(&world, &[], &["hello"]);
    let file = world.session_file();
    world.restart_fake(&["--limit", "10"]);
    let ended = session(&world, &["--continue"], &["next"]);

    let said = [
        "[the API refused the request as too long; trying to compact]",
        "[too long still; asking for a summary of nothing, so the conversation is lost]",
        "[compaction failed: API returned 400",
        "; the conversation is kept whole]\n[your line was not sent]",
    ];
    for words in said {
        assert_says(&ended.stdout, words);
    }
    let requests = world.requests();
    let last = message_texts(requests.last().unwrap());
    assert_eq!(last, [LEFT_OUT, SUMMARY_REQUEST]);
    assert!(records_of(&file, "compact").is_empty());
    let last = records(&file).pop().unwrap();
    assert_eq!(last["type"], "drop");
    assert_eq!(last["keep"], 2);
}

#[test]
fn a_line_still_too_long_after_a_compaction_is_not_sent_a_third_time() {
    let world = World::with_fake(&["--limit", "30000"]);
    let long = "x".repeat(31_000);
    let ended = session(&world, &[], &["hello", &long]);

    assert_says(
        &ended.stdout,
        "[still too long right after a compaction]\n[your line was not sent]",
    );
    let sent = world
        .requests()
        .iter()
        .filter(|r| last_text(r) == long)
        .count();
    assert_eq!(sent, 2);
}

#[test]
fn a_turn_refused_after_its_tools_ran_is_not_sent_again() {
    let world = World::with_fake(&["--limit", "30000"]);
    let line = format!("{}\n", "y".repeat(99));
    std::fs::write(world.project.join("big.txt"), line.repeat(400)).unwrap();
    let ended = session(&world, &[], &["hello", "read big.txt", "next"]);

    assert_says(&ended.stdout, "[compacted into a summary of ");
    assert_says(
        &ended.stdout,
        "[its tools had already run, so do not send your line as it was; send what is left of it]",
    );
    let requests = world.requests();
    let sent = requests
        .iter()
        .filter(|r| !is_summary_request(r) && message_texts(r).iter().any(|t| t == "read big.txt"))
        .count();
    assert_eq!(sent, 2);
    let last = message_texts(requests.last().unwrap());
    assert!(last[0].starts_with(SUMMARY_PREFIX), "{last:?}");
    assert_eq!(last.last().unwrap(), "next");
}

#[test]
fn a_first_line_too_long_on_its_own_leaves_nothing_to_summarize() {
    let world = World::with_fake(&["--limit", "30000"]);
    let long = "x".repeat(31_000);
    let ended = session(&world, &[], &[&long, "hello"]);

    assert_says(
        &ended.stdout,
        "[too long, with nothing in the conversation to summarize; the instruction files are read again with your next line]\n[your line was not sent]",
    );
    let requests = world.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(message_texts(&requests[1]), ["hello"]);
}

#[test]
fn ctrl_c_during_a_request_drops_the_turn() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("hello");
    repl.prompt();
    repl.send("hold");
    world.await_requests(2);
    assert_eq!(world.fake.released(), 0);
    repl.interrupt("[cancelled; this request was dropped from the conversation]");
    assert!(world.fake.out.find(0, "released", WAIT).is_some());
    repl.prompt();
    repl.send("next");
    repl.prompt();
    assert!(repl.finish().status.success());

    let requests = world.requests();
    assert_eq!(message_texts(&requests[2]), ["hello", "ok", "next"]);
    let drops = records_of(&world.session_file(), "drop");
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0]["keep"], 2);
}

#[test]
fn ctrl_c_during_a_compaction_keeps_the_conversation_and_drops_the_line() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("big sumhold");
    repl.prompt();
    repl.send("next");
    let requests = world.await_requests(2);
    assert!(is_summary_request(&requests[1]));
    assert_eq!(world.fake.released(), 0);
    repl.interrupt("[compaction cancelled]");
    assert!(world.fake.out.find(0, "released", WAIT).is_some());
    let rest = repl.prompt();
    assert!(rest.contains("[your line was not sent]"), "{rest}");
    assert!(repl.finish().status.success());

    assert_eq!(world.requests().len(), 2);
    let file = world.session_file();
    assert!(records_of(&file, "compact").is_empty());
    assert_eq!(records_of(&file, "message").len(), 2);
}

#[test]
fn ctrl_c_at_the_prompt_quits() {
    let world = World::new();
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("hello");
    repl.prompt();
    let status = repl
        .sigint_until(|repl, wait| repl.exited_within(wait))
        .expect("the REPL did not quit");
    assert!(status.success());
}

const DIAGNOSTICS: &str = "<new-diagnostics>";
const MAY_SERVERS_START: &str = "start language servers here? [y]es / [n]o: ";

fn with_language_server(world: &World, flags: &[&str]) -> PathBuf {
    let log = world.folder("lsp").join("events.jsonl");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fake_lsp.py");
    let mut args = vec![script.display().to_string(), "--log".into()];
    args.push(log.display().to_string());
    args.extend(flags.iter().map(|flag| flag.to_string()));
    let settings = json!({ "lspServers": { "fake": {
        "command": "python3", "args": args, "extensionToLanguage": { ".zz": "zz" }
    }}});
    let folder = world.home.join(".just-harness");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("settings.json"), settings.to_string()).unwrap();
    log
}

fn server_events(log: &Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == kind)
        .collect()
}

fn await_server_events(log: &Path, kind: &str, count: usize) -> Vec<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let events = server_events(log, kind);
        if events.len() >= count {
            std::thread::sleep(Duration::from_millis(200));
            return events;
        }
        assert!(
            Instant::now() < deadline,
            "{} of {count} {kind} events",
            events.len()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_allowed(repl: &mut Repl, file: &str) {
    repl.prompt();
    repl.send(&format!("write {file}"));
    repl.expect("allow? ");
    repl.send("y");
}

#[test]
fn diagnostics_after_the_last_reply_go_with_the_next_line_and_the_server_ends_with_the_repl() {
    let world = World::new();
    let log = with_language_server(&world, &["--bad", "written"]);
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    let asked = repl.expect(MAY_SERVERS_START);
    assert_says(&asked, "language server fake");
    assert_says(&asked, &world.project.display().to_string());
    assert_says(&asked, "python3 ");
    assert_says(&asked, "run this repository's own code");
    assert_says(&asked, "language-servers.json");
    repl.send("sure");
    repl.expect(MAY_SERVERS_START);
    repl.send("y");
    repl.prompt();
    await_server_events(&log, "published", 1);
    repl.send("next line");
    repl.prompt();
    let ended = repl.finish();
    assert!(ended.status.success());

    let requests = world.requests();
    assert_eq!(requests.len(), 3);
    let line = texts(requests[2]["messages"].as_array().unwrap().last().unwrap());
    assert_eq!(line.len(), 2, "{line:?}");
    assert_eq!(line[0], "next line");
    assert!(line[1].starts_with(DIAGNOSTICS), "{}", line[1]);
    assert_says(&line[1], "written [E1] (fake)");
    assert_eq!(server_events(&log, "exit")[0]["status"], 0);

    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "b.zz");
    let seen = repl.prompt();
    assert_never_says(&seen, "start language servers");
    await_server_events(&log, "published", 2);
    repl.finish();
}

#[test]
fn a_line_typed_before_the_question_about_servers_does_not_answer_it() {
    let world = World::new();
    let log = with_language_server(&world, &[]);
    let mut repl = world.repl(&[]);
    repl.prompt();
    repl.send("write a.zz");
    repl.expect("allow? ");
    repl.send("y\ny");
    let asked = repl.expect(MAY_SERVERS_START);
    assert_says(&asked, "1 line(s) typed ahead were dropped");
    repl.send("n");
    repl.prompt();
    repl.finish();
    assert!(!log.exists());
}

#[test]
fn a_no_to_language_servers_is_kept_and_starts_none() {
    let world = World::new();
    let log = with_language_server(&world, &["--bad", "written"]);
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("n");
    repl.prompt();
    repl.finish();

    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    let seen = repl.prompt();
    assert_never_says(&seen, "start language servers");
    repl.finish();
    assert!(!log.exists());
}

#[test]
fn a_repository_cannot_name_a_language_server_or_allow_one() {
    let world = World::new();
    let log = with_language_server(&world, &["--bad", "written"]);
    let settings = std::fs::read(world.home.join(".just-harness/settings.json")).unwrap();
    std::fs::write(world.home.join(".just-harness/settings.json"), "{}").unwrap();
    let inside = world.project.join(".just-harness");
    std::fs::create_dir(&inside).unwrap();
    std::fs::write(inside.join("settings.json"), &settings).unwrap();
    let yes = json!({ world.project.display().to_string(): true }).to_string();
    std::fs::write(inside.join("language-servers.json"), yes).unwrap();
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    let seen = repl.prompt();
    assert_never_says(&seen, "start language servers");
    repl.finish();
    assert!(!log.exists());

    std::fs::write(world.home.join(".just-harness/settings.json"), &settings).unwrap();
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("n");
    repl.prompt();
    repl.finish();
}

#[test]
fn a_cancelled_turn_gives_its_diagnostics_back_and_leaves_the_server_running() {
    let world = World::new();
    let log = with_language_server(&world, &["--bad", "written"]);
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("y");
    repl.prompt();
    await_server_events(&log, "published", 1);
    repl.send("hold");
    let requests = world.await_requests(3);
    assert_says(&last_text(&requests[2]), DIAGNOSTICS);
    repl.interrupt("this request was dropped");
    repl.prompt();
    repl.send("again");
    repl.prompt();
    let requests = world.requests();
    assert_says(&last_text(&requests[3]), "again");
    assert_says(&last_text(&requests[3]), DIAGNOSTICS);
    repl.send("and again");
    write_allowed(&mut repl, "b.zz");
    await_server_events(&log, "published", 2);
    repl.prompt();
    repl.finish();

    let requests = world.requests();
    assert_eq!(
        count(&message_texts(&requests[4]).join("\n"), DIAGNOSTICS),
        1
    );
    assert_eq!(server_events(&log, "start").len(), 1);
}

#[test]
fn a_turn_the_api_refuses_gives_its_diagnostics_back() {
    let mut world = World::new();
    let log = with_language_server(&world, &["--bad", "written"]);
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("y");
    repl.prompt();
    await_server_events(&log, "published", 1);
    repl.send("overflow");
    repl.expect("compacted into a summary");
    repl.prompt();
    repl.finish();
    world.fake.child.kill().unwrap();

    let requests = world.requests();
    let refused = requests
        .iter()
        .position(|r| last_text(r).starts_with("overflow"))
        .unwrap();
    assert_says(&last_text(&requests[refused]), DIAGNOSTICS);
    let resent = &requests[refused + 1..];
    assert!(
        resent
            .iter()
            .any(|r| !is_summary_request(r) && last_text(r).contains(DIAGNOSTICS)),
        "the line went again without them"
    );
}

#[test]
fn a_language_server_that_cannot_start_is_said_and_the_work_goes_on() {
    let world = World::new();
    let folder = world.home.join(".just-harness");
    std::fs::create_dir_all(&folder).unwrap();
    let settings = |config: Value| {
        std::fs::write(
            folder.join("settings.json"),
            json!({ "lspServers": { "fake": config } }).to_string(),
        )
        .unwrap()
    };
    settings(json!({ "command": "no-such-server", "extensionToLanguage": { ".zz": "zz" } }));
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("y");
    repl.prompt();
    let ended = repl.finish();
    assert!(ended.status.success());
    assert_says(
        &ended.stdout,
        "language server fake could not be started: no-such-server",
    );

    settings(
        json!({ "command": "x", "transport": "socket", "extensionToLanguage": { ".zz": "zz" } }),
    );
    let ended = world.repl(&[]).finish();
    assert!(!ended.status.success());
    assert_says(&ended.stderr, "transport is not supported");
}

#[test]
fn a_language_server_that_ignores_the_end_does_not_hold_it() {
    let world = World::new();
    let log = with_language_server(&world, &["--deaf"]);
    let mut repl = world.repl(&[]);
    write_allowed(&mut repl, "a.zz");
    repl.expect(MAY_SERVERS_START);
    repl.send("y");
    repl.prompt();
    let start = &await_server_events(&log, "start", 1)[0];
    let pid = start["pid"].as_i64().unwrap() as libc::pid_t;
    let before = Instant::now();
    assert!(repl.finish().status.success());
    assert!(
        before.elapsed() < Duration::from_secs(5),
        "{:?}",
        before.elapsed()
    );
    let deadline = Instant::now() + WAIT;
    // SAFETY: signal 0 sends nothing; `kill` only says whether the process exists.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "the server outlived the REPL");
        std::thread::sleep(Duration::from_millis(10));
    }
}
