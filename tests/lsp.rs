use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use just_harness::lsp::{
    Consent, LanguageServers, MAX_MESSAGE_CHARS, MAX_RESTARTS, ServerConfig, StartQuestion,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    log: PathBuf,
    answers: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let root = top.join("project");
        std::fs::create_dir(&root).unwrap();
        World {
            _dir: dir,
            root,
            log: top.join("lsp.jsonl"),
            answers: top.join("home/language-servers.json"),
        }
    }

    fn config(&self, flags: &[&str]) -> Value {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fake_lsp.py");
        let mut args = vec![
            script.display().to_string(),
            "--log".into(),
            self.log.display().to_string(),
        ];
        args.extend(flags.iter().map(|flag| flag.to_string()));
        json!({ "command": "python3", "args": args, "extensionToLanguage": { ".zz": "zedzed" } })
    }

    fn with_config(&self, config: Value) -> LanguageServers {
        let configs = ServerConfig::parse_all(&json!({ "fake": config })).unwrap();
        LanguageServers::new(configs, &self.root, Consent::new(&self.answers, &self.root))
    }

    /// Servers the user has already allowed here.
    fn servers(&self, flags: &[&str]) -> LanguageServers {
        let servers = self.with_config(self.config(flags));
        servers.answer(true);
        servers
    }

    fn write(&self, servers: &LanguageServers, name: &str, text: &str) {
        servers.written(self.root.join(name), text.into());
    }

    fn shown(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == kind)
            .collect()
    }

    async fn await_events(&self, kind: &str, count: usize) -> Vec<Value> {
        until(&format!("{count} {kind} events"), || {
            Some(self.events(kind)).filter(|events| events.len() >= count)
        })
        .await
    }

    /// The messages of one method the server got, as sent.
    fn got(&self, method: &str) -> Vec<Value> {
        self.events("message")
            .into_iter()
            .map(|event| event["message"].clone())
            .filter(|message| message["method"] == method)
            .collect()
    }

    /// Once the server has published `count` times and what it published has
    /// had time to arrive.
    async fn published(&self, count: usize) {
        self.await_events("published", count).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < deadline, "waited for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn notices(servers: &LanguageServers, count: usize) -> Vec<String> {
    let mut all = Vec::new();
    until(&format!("{count} notices"), || {
        all.extend(servers.take_notices());
        (all.len() >= count).then(|| all.clone())
    })
    .await
}

fn alive(pid: &Value) -> bool {
    let pid = pid.as_i64().unwrap() as libc::pid_t;
    // SAFETY: signal 0 sends nothing; `kill` only says whether the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn lines_of(text: &str, mark: char) -> usize {
    text.matches(&format!("\n  {mark} ")).count()
}

#[tokio::test]
async fn diagnostics_come_in_claude_codes_form_errors_first() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(
        &servers,
        "a.zz",
        "HINT four\nINFO three\nWARN two\nBAD one\nPLAIN five\n",
    );
    world.published(1).await;

    assert_eq!(
        servers.take_diagnostics().unwrap(),
        format!(
            "<new-diagnostics>The following new diagnostic issues were detected:\n\n{}:\n  \
             ✘ [Line 4:3] BAD one [E4] (fake)\n  \
             ✘ [Line 5:3] PLAIN five\n  \
             ⚠ [Line 3:3] WARN two [E3] (fake)\n  \
             ℹ [Line 2:3] INFO three [E2] (fake)\n  \
             ★ [Line 1:3] HINT four [E1] (fake)</new-diagnostics>",
            world.shown("a.zz")
        )
    );
}

#[tokio::test]
async fn what_is_still_wrong_comes_again_after_each_change_and_only_then() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "BAD one\nBAD two\nAGAIN\n");
    world.published(2).await;
    let first = servers.take_diagnostics().unwrap();
    assert_eq!(lines_of(&first, '✘'), 2, "{first}");
    servers.turn_kept();
    assert_eq!(servers.take_diagnostics(), None);

    world.write(&servers, "a.zz", "fine\nBAD one\n");
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "before the server has looked again"
    );
    world.published(3).await;
    let second = servers.take_diagnostics().unwrap();
    assert!(second.contains("[Line 2:3] BAD one"), "{second}");
    assert_eq!(lines_of(&second, '✘'), 1, "{second}");

    world.write(&servers, "a.zz", "fine\n");
    world.published(4).await;
    assert_eq!(servers.take_diagnostics(), None);
}

#[tokio::test]
async fn the_same_diagnostics_published_twice_in_a_turn_are_sent_once() {
    let world = World::new();
    let servers = world.servers(&["--delay", "0"]);
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    assert!(servers.take_diagnostics().is_some());
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "the turn is still under way"
    );
}

#[tokio::test]
async fn a_file_brings_at_most_ten_the_most_severe() {
    let world = World::new();
    let servers = world.servers(&[]);
    let text = "WARN w\n".repeat(8) + &"BAD b\n".repeat(4);
    world.write(&servers, "a.zz", &text);
    world.published(1).await;

    let entry = servers.take_diagnostics().unwrap();
    assert_eq!(
        (lines_of(&entry, '✘'), lines_of(&entry, '⚠')),
        (4, 6),
        "{entry}"
    );
    servers.turn_kept();
    assert_eq!(servers.take_diagnostics(), None);
}

#[tokio::test]
async fn a_file_past_thirty_in_an_entry_comes_whole_with_the_next() {
    let world = World::new();
    let servers = world.servers(&[]);
    for name in ["a.zz", "b.zz", "c.zz"] {
        world.write(&servers, name, &"BAD x\n".repeat(9));
    }
    world.write(&servers, "d.zz", &"BAD x\n".repeat(4));
    world.published(4).await;

    let first = servers.take_diagnostics().unwrap();
    assert_eq!(lines_of(&first, '✘'), 27, "{first}");
    assert!(!first.contains("d.zz"), "{first}");
    let next = servers.take_diagnostics().unwrap();
    assert_eq!(lines_of(&next, '✘'), 4, "{next}");
    assert!(next.contains("d.zz"), "{next}");
}

#[tokio::test]
async fn a_file_that_waited_goes_before_files_due_later() {
    let world = World::new();
    let servers = world.servers(&[]);
    let full = ["a.zz", "b.zz", "c.zz"];
    for name in full {
        world.write(&servers, name, &"BAD x\n".repeat(10));
    }
    world.write(&servers, "d.zz", "BAD x\n");
    world.published(4).await;
    assert!(!servers.take_diagnostics().unwrap().contains("d.zz"));

    for name in full {
        world.write(&servers, name, &"BAD y\n".repeat(10));
    }
    world.write(&servers, "e.zz", "SILENT\nOTHER d.zz 1\n");
    world.published(8).await;
    let next = servers.take_diagnostics().unwrap();
    assert!(next.contains("d.zz") && !next.contains("c.zz"), "{next}");
}

#[tokio::test]
async fn files_the_model_did_not_change_bring_thirty_for_each_change() {
    let world = World::new();
    let servers = world.servers(&[]);
    let others: String = (1..=5).map(|n| format!("OTHER o{n}.zz 8\n")).collect();
    let text = "BAD x\n".repeat(4) + &others;
    world.write(&servers, "a.zz", &text);
    world.published(6).await;
    let first = servers.take_diagnostics().unwrap();
    assert_eq!(
        (lines_of(&first, '✘'), lines_of(&first, '⚠')),
        (4, 24),
        "{first}"
    );
    assert!(
        first.contains("o3.zz") && !first.contains("o4.zz"),
        "{first}"
    );
    servers.turn_kept();
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "the rest waits for a change"
    );

    world.write(&servers, "b.zz", "SILENT\n");
    world.await_events("message", 6).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "and for the server to say it again"
    );

    world.write(&servers, "a.zz", &others);
    world.published(12).await;
    let next = servers.take_diagnostics().unwrap();
    assert!(next.contains("o4.zz") && next.contains("o5.zz"), "{next}");
    assert_eq!(lines_of(&next, '⚠'), 16, "{next}");
}

#[tokio::test]
async fn thirty_for_a_change_counts_every_entry_after_it() {
    let world = World::new();
    let servers = world.servers(&[]);
    let others: String = (1..=3).map(|n| format!("OTHER o{n}.zz 8\n")).collect();
    let later = "SILENT\nLATER 1 o4.zz 8\nLATER 2 o5.zz 2\nLATER 3 a.zz 2\nLATER 4 o6.zz 1\n";
    world.write(&servers, "a.zz", &(others + later));
    world.published(3).await;
    assert_eq!(lines_of(&servers.take_diagnostics().unwrap(), '⚠'), 24);
    world.published(4).await;
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "eight more would pass thirty"
    );
    world.published(5).await;
    assert_eq!(
        servers.take_diagnostics(),
        None,
        "after one that did not fit"
    );
    world.published(6).await;
    let own = servers.take_diagnostics().unwrap();
    assert!(own.contains("a.zz:") && !own.contains("elsewhere"), "{own}");

    world.published(7).await;
    world.write(&servers, "b.zz", "SILENT\n");
    assert_eq!(servers.take_diagnostics(), None, "said before this change");
}

#[tokio::test]
async fn a_changed_file_that_waits_leaves_no_room_for_other_files() {
    let world = World::new();
    let servers = world.servers(&[]);
    for name in ["a.zz", "b.zz", "c.zz"] {
        world.write(&servers, name, &"BAD x\n".repeat(9));
    }
    world.write(&servers, "d.zz", &("BAD x\n".repeat(9) + "OTHER o.zz 1\n"));
    world.published(5).await;
    let first = servers.take_diagnostics().unwrap();
    assert!(!first.contains("o.zz"), "{first}");
    let next = servers.take_diagnostics().unwrap();
    assert!(next.contains("d.zz") && !next.contains("o.zz"), "{next}");
}

#[tokio::test]
async fn other_files_with_errors_go_before_those_with_warnings() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(
        &servers,
        "a.zz",
        "WARN x\nOTHER o1.zz 9\nOTHER o2.zz 9\nOTHER o3.zz 9\nOTHER o4.zz 9\nBROKEN bad.zz 3\n",
    );
    world.published(6).await;
    let entry = servers.take_diagnostics().unwrap();
    let at = |name: &str| {
        entry
            .find(name)
            .unwrap_or_else(|| panic!("no {name} in {entry}"))
    };
    assert!(
        at("a.zz") < at("bad.zz") && at("bad.zz") < at("o1.zz"),
        "{entry}"
    );
    assert_eq!(
        (lines_of(&entry, '✘'), lines_of(&entry, '⚠')),
        (3, 19),
        "{entry}"
    );
}

#[tokio::test]
async fn a_dropped_turn_gives_back_what_it_said_of_other_files() {
    let world = World::new();
    let servers = world.servers(&[]);
    let others: String = (1..=4).map(|n| format!("OTHER o{n}.zz 10\n")).collect();
    world.write(
        &servers,
        "a.zz",
        &(others.clone() + "SILENT\n" + "LATER 1 o1.zz 10\n"),
    );
    world.published(4).await;
    let sent = servers.take_diagnostics().unwrap();
    assert_eq!(lines_of(&sent, '⚠'), 30);
    world.published(5).await;
    servers.turn_dropped();
    let again = servers.take_diagnostics().unwrap();
    for name in ["o1.zz", "o2.zz", "o3.zz"] {
        assert!(again.contains(name), "{name}: {again}");
    }
    assert!(!again.contains("o4.zz"), "{again}");
}

#[tokio::test]
async fn a_dropped_turn_gives_no_room_back_for_what_an_earlier_turn_kept() {
    let world = World::new();
    let servers = world.servers(&[]);
    let others: String = (1..=3).map(|n| format!("OTHER o{n}.zz 10\n")).collect();
    world.write(&servers, "a.zz", &(others + "SILENT\nLATER 1 o4.zz 8\n"));
    world.published(3).await;
    assert_eq!(lines_of(&servers.take_diagnostics().unwrap(), '⚠'), 30);
    servers.turn_kept();
    servers.turn_dropped();
    world.published(4).await;
    assert_eq!(servers.take_diagnostics(), None);
}

#[tokio::test]
async fn thirty_fit_in_one_entry() {
    let world = World::new();
    let servers = world.servers(&[]);
    for name in ["a.zz", "b.zz", "c.zz"] {
        world.write(&servers, name, &"BAD x\n".repeat(10));
    }
    world.published(3).await;
    assert_eq!(lines_of(&servers.take_diagnostics().unwrap(), '✘'), 30);
}

#[tokio::test]
async fn a_file_the_model_did_not_change_is_marked_comes_last_and_is_not_repeated() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "BAD one\nOTHER b.zz 2\n");
    world.published(2).await;
    assert_eq!(
        servers.take_diagnostics().unwrap(),
        format!(
            "<new-diagnostics>The following diagnostic issues were detected. They are new, except \
             that those in a file marked (elsewhere) may have been there before your edits, or your \
             edits may have caused them:\n\n{}:\n  ✘ [Line 1:3] BAD one [E1] (fake)\n\n\
             {} (elsewhere):\n  ⚠ [Line 1:1] other 1\n  ⚠ [Line 1:1] other 2</new-diagnostics>",
            world.shown("a.zz"),
            world.shown("b.zz")
        )
    );
    servers.turn_kept();

    world.write(&servers, "a.zz", "BAD one\nOTHER b.zz 2\n");
    world.published(4).await;
    let second = servers.take_diagnostics().unwrap();
    assert!(!second.contains("b.zz"), "{second}");
}

#[tokio::test]
async fn a_dropped_turns_diagnostics_are_due_again() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    let sent = servers.take_diagnostics().unwrap();
    servers.turn_dropped();
    assert_eq!(servers.take_diagnostics().unwrap(), sent);
    servers.turn_kept();
    servers.turn_dropped();
    assert_eq!(servers.take_diagnostics(), None, "that turn was kept");
}

#[tokio::test]
async fn a_long_message_is_cut() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(
        &servers,
        "a.zz",
        &format!("LONG {MAX_MESSAGE_CHARS}\nLONG {}\n", MAX_MESSAGE_CHARS + 1),
    );
    world.published(1).await;
    let entry = servers.take_diagnostics().unwrap();
    let whole = "x".repeat(MAX_MESSAGE_CHARS);
    assert!(
        entry.contains(&format!("[Line 1:3] {whole} [E1]")),
        "{entry}"
    );
    assert!(
        entry.contains(&format!("[Line 2:3] {whole}…[truncated] [E2]")),
        "{entry}"
    );
}

#[tokio::test]
async fn diagnostics_about_an_earlier_version_are_left_out() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "BAD one\nVERSION 0\n");
    world.published(1).await;
    assert!(servers.take_diagnostics().is_some());

    world.write(&servers, "a.zz", "BAD one\nVERSION -1\n");
    world.published(2).await;
    assert_eq!(servers.take_diagnostics(), None);
}

#[tokio::test]
async fn the_server_is_opened_with_the_file_and_told_of_each_change_whole() {
    let world = World::new();
    let mut config = world.config(&["--init-delay", "0"]);
    config["env"] = json!({ "FAKE_SETTING": "seen" });
    config["initializationOptions"] = json!({ "check": { "command": "clippy" } });
    let servers = world.with_config(config);
    servers.answer(true);
    let name = "a é#1.ZZ";
    world.write(&servers, name, "one\n");
    world.published(1).await;
    world.write(&servers, name, "BAD two\n");
    world.published(2).await;
    assert!(
        servers
            .take_diagnostics()
            .unwrap()
            .contains(&world.shown(name))
    );
    world.await_events("message", 6).await;

    let start = &world.events("start")[0];
    assert_eq!(start["folder"], world.root.display().to_string());
    assert_eq!(start["env"]["FAKE_SETTING"], "seen");
    assert_eq!(
        start["group"], start["pid"],
        "a Ctrl-C reaches the harness's own group"
    );

    let root = format!("file://{}", world.root.display());
    let initialize = &world.got("initialize")[0]["params"];
    assert_eq!(initialize["rootUri"], root);
    assert_eq!(
        initialize["workspaceFolders"],
        json!([{ "uri": root, "name": "project" }])
    );
    assert_eq!(initialize["processId"], std::process::id());
    assert_eq!(
        initialize["initializationOptions"],
        json!({ "check": { "command": "clippy" } })
    );

    let uri = format!("{root}/a%20%C3%A9%231.ZZ");
    let messages: Vec<Value> = world.events("message")[1..]
        .iter()
        .map(|event| json!([event["message"]["method"], event["message"]["params"]]))
        .collect();
    assert_eq!(
        messages,
        [
            json!(["initialized", {}]),
            json!(["textDocument/didOpen", { "textDocument": { "uri": uri, "languageId": "zedzed", "version": 1, "text": "one\n" } }]),
            json!(["textDocument/didSave", { "textDocument": { "uri": uri } }]),
            json!(["textDocument/didChange", { "textDocument": { "uri": uri, "version": 2 }, "contentChanges": [{ "text": "BAD two\n" }] }]),
            json!(["textDocument/didSave", { "textDocument": { "uri": uri } }]),
        ]
    );
}

#[tokio::test]
async fn a_request_from_the_server_is_answered() {
    let world = World::new();
    let servers = world.servers(&[
        "--ask",
        "workspace/configuration",
        "--ask",
        "client/registerCapability",
        "--ask",
        "workspace/applyEdit",
    ]);
    world.write(&servers, "a.zz", "BAD one\n");
    let answers = until("three answers", || {
        let answers: Vec<Value> = world
            .events("message")
            .iter()
            .map(|event| event["message"].clone())
            .filter(|message| {
                message["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("ask-"))
            })
            .collect();
        (answers.len() == 3).then_some(answers)
    })
    .await;
    assert_eq!(
        answers[0],
        json!({ "jsonrpc": "2.0", "id": "ask-0", "result": [null, null] })
    );
    assert_eq!(
        answers[1],
        json!({ "jsonrpc": "2.0", "id": "ask-1", "result": null })
    );
    assert_eq!(answers[2]["error"]["code"], -32601);
    world.published(1).await;
    assert!(servers.take_diagnostics().is_some());
}

#[tokio::test]
async fn a_write_does_not_wait_for_a_slow_server_which_gets_the_last_text() {
    let world = World::new();
    let servers = world.servers(&["--init-delay", "1.5"]);
    let before = Instant::now();
    world.write(&servers, "a.zz", "BAD one\n");
    world.write(&servers, "a.zz", "BAD two\n");
    world.write(&servers, "b.zz", "BAD three\n");
    assert!(before.elapsed() < Duration::from_secs(1));
    assert_eq!(servers.take_diagnostics(), None);

    world.published(2).await;
    let texts: Vec<Value> = world
        .got("textDocument/didOpen")
        .iter()
        .map(|m| m["params"]["textDocument"]["text"].clone())
        .collect();
    assert_eq!(texts, ["BAD two\n", "BAD three\n"]);
    assert!(world.got("textDocument/didChange").is_empty());
    let entry = servers.take_diagnostics().unwrap();
    assert!(
        entry.contains("BAD two") && entry.contains("BAD three"),
        "{entry}"
    );
}

#[tokio::test]
async fn a_crashed_server_starts_again_at_the_next_change_three_times() {
    let world = World::new();
    let servers = world.servers(&[]);
    let starts = MAX_RESTARTS as usize + 1;
    assert_eq!(starts, 4);
    for start in 1..=starts {
        world.write(&servers, "a.zz", "CRASH\n");
        world.await_events("exit", start).await;
        let said = notices(&servers, 1).await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("fake") && said[0].contains("exit status: 3"),
            "{said:?}"
        );
        assert_eq!(
            said[0].contains("not started again"),
            start == starts,
            "{said:?}"
        );
        assert_eq!(world.events("start").len(), start);
    }

    world.write(&servers, "a.zz", "BAD one\n");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(world.events("start").len(), starts);
    assert_eq!(servers.take_diagnostics(), None);
}

#[tokio::test]
async fn a_restarted_server_opens_the_file_anew_and_reports_it() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "CRASH\n");
    notices(&servers, 1).await;
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    assert!(servers.take_diagnostics().unwrap().contains("BAD one"));
    assert_eq!(world.got("textDocument/didOpen").len(), 2);
}

#[tokio::test]
async fn a_server_that_never_gets_ready_is_given_up() {
    for (flag, why) in [
        ("--die", "exit status: 4"),
        ("--noise", "something other than protocol messages"),
        ("--refuse", "not today"),
    ] {
        let world = World::new();
        let servers = world.servers(&[flag]);
        world.write(&servers, "a.zz", "SILENT\n");
        if flag == "--noise" {
            for start in 2..=4 {
                notices(&servers, 1).await;
                world.write(&servers, "a.zz", "SILENT\n");
                world.await_events("start", start).await;
            }
            let said = notices(&servers, 1).await;
            assert!(
                said[0].contains(why) && said[0].contains("not started again"),
                "{said:?}"
            );
        } else {
            let said = notices(&servers, 4).await;
            assert!(said.iter().all(|notice| notice.contains(why)), "{said:?}");
            assert!(said[3].contains("not started again"), "{said:?}");
        }
        assert_eq!(world.events("start").len(), 4, "{flag}");
        for start in world.events("start") {
            until("the stopped server's end", || {
                (!alive(&start["pid"])).then_some(())
            })
            .await;
        }
    }
}

#[tokio::test]
async fn a_missing_program_is_said_once_and_tried_again_at_the_next_change() {
    let world = World::new();
    let program = world.log.with_file_name("no-such-server");
    let mut config = world.config(&[]);
    config["command"] = json!(program);
    let servers = world.with_config(config);
    servers.answer(true);
    world.write(&servers, "a.zz", "BAD one\n");
    let said = notices(&servers, 1).await;
    assert!(
        said[0].contains("no-such-server") && said[0].contains("could not be started"),
        "{said:?}"
    );
    world.write(&servers, "a.zz", "BAD two\n");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(servers.take_notices().is_empty());
    assert_eq!(servers.take_diagnostics(), None);

    let python = std::process::Command::new("python3")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    let python = String::from_utf8(python.stdout).unwrap();
    std::os::unix::fs::symlink(python.trim(), &program).unwrap();
    world.write(&servers, "b.zz", "BAD three\nOTHER a.zz 1\n");
    world.published(2).await;
    let entry = servers.take_diagnostics().unwrap();
    assert!(entry.contains("BAD three"), "{entry}");
    assert!(
        entry.contains("a.zz:\n  ⚠"),
        "what it says of the file it was not told of: {entry}"
    );
    assert_eq!(world.got("textDocument/didOpen").len(), 1);
    assert!(servers.take_notices().is_empty());
}

#[tokio::test]
async fn what_was_said_before_a_change_reached_the_server_is_not_sent() {
    let world = World::new();
    let servers = world.servers(&[]);
    for round in 0..60 {
        world.write(&servers, "a.zz", "BAD old\nVERSION 0\n");
        while world.events("published").len() <= round {
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
        for _ in 0..round % 6 {
            tokio::task::yield_now().await;
        }
        world.write(&servers, "a.zz", "SILENT\n");
        world.await_events("message", 2 + 4 * (round + 1)).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(servers.take_diagnostics(), None, "round {round}");
    }
}

#[tokio::test]
async fn a_server_that_leaves_without_answering_shutdown_has_ended() {
    let world = World::new();
    let servers = world.servers(&["--abrupt"]);
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    let before = Instant::now();
    servers.shut_down().await;
    assert!(
        before.elapsed() < Duration::from_secs(1),
        "{:?}",
        before.elapsed()
    );
    assert_eq!(servers.take_notices(), Vec::<String>::new());
}

#[tokio::test]
async fn shutting_down_asks_the_server_to_leave() {
    let world = World::new();
    let servers = world.servers(&[]);
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    let before = Instant::now();
    servers.shut_down().await;
    assert!(
        before.elapsed() < Duration::from_secs(2),
        "{:?}",
        before.elapsed()
    );
    assert_eq!(world.got("shutdown").len(), 1);
    assert_eq!(world.events("exit")[0]["status"], 0);
    assert!(servers.take_notices().is_empty());
}

#[tokio::test]
async fn a_server_that_does_not_leave_is_killed_soon() {
    for (flags, soon) in [(&["--deaf"][..], 4), (&["--init-delay", "60"], 1)] {
        let world = World::new();
        let servers = world.servers(flags);
        world.write(&servers, "a.zz", "BAD one\n");
        world.await_events("message", 1).await;
        let before = Instant::now();
        servers.shut_down().await;
        assert!(
            before.elapsed() < Duration::from_secs(soon),
            "{:?}",
            before.elapsed()
        );
        let pid = &world.events("start")[0]["pid"];
        until("the server's end", || (!alive(pid)).then_some(())).await;
    }
}

#[tokio::test]
async fn nothing_starts_before_a_yes_and_the_answer_is_kept_for_the_repository() {
    let world = World::new();
    let file = world.root.join("a.zz");
    let servers = world.with_config(world.config(&[]));
    assert_eq!(servers.question(&world.root.join("a.txt")), None);
    assert_eq!(
        servers.question(&file).unwrap(),
        StartQuestion {
            server: "fake".into(),
            command: format!(
                "python3 {}/examples/fake_lsp.py --log {}",
                env!("CARGO_MANIFEST_DIR"),
                world.log.display()
            ),
            repository: world.root.clone(),
            saved_in: world.answers.clone(),
        }
    );
    servers.written(file.clone(), "BAD one\n".into());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(world.events("start").is_empty(), "started unanswered");
    assert!(servers.question(&file).is_some(), "not answered yet");
    servers.answer(false);
    assert_eq!(servers.question(&file), None);

    let servers = world.with_config(world.config(&[]));
    assert_eq!(servers.question(&file), None, "answered in an earlier run");
    servers.written(file.clone(), "BAD one\n".into());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(world.events("start").is_empty());

    let elsewhere = LanguageServers::new(
        ServerConfig::parse_all(&json!({ "fake": world.config(&[]) })).unwrap(),
        &world.root,
        Consent::new(&world.answers, "/another/repository"),
    );
    assert!(elsewhere.question(&file).is_some());
    elsewhere.answer(true);
    assert_eq!(
        serde_json::from_str::<Value>(&std::fs::read_to_string(&world.answers).unwrap()).unwrap(),
        json!({ world.root.display().to_string(): false, "/another/repository": true })
    );
}

#[tokio::test]
async fn a_saved_yes_starts_the_server_unasked() {
    let world = World::new();
    world.servers(&[]);
    let servers = world.with_config(world.config(&[]));
    assert_eq!(servers.question(&world.root.join("a.zz")), None);
    world.write(&servers, "a.zz", "BAD one\n");
    world.published(1).await;
    assert!(servers.take_diagnostics().is_some());
}

#[tokio::test]
async fn unreadable_answers_start_nothing_and_are_left_as_they_are() {
    let world = World::new();
    std::fs::create_dir_all(world.answers.parent().unwrap()).unwrap();
    std::fs::write(&world.answers, "not json").unwrap();
    let servers = world.with_config(world.config(&[]));
    assert_eq!(servers.question(&world.root.join("a.zz")), None);
    let said = servers.take_notices();
    assert!(said[0].contains("language-servers.json"), "{said:?}");
    world.write(&servers, "a.zz", "BAD one\n");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(world.events("start").is_empty());

    servers.answer(true);
    let said = servers.take_notices();
    assert!(said[0].contains("this run only"), "{said:?}");
    assert_eq!(std::fs::read_to_string(&world.answers).unwrap(), "not json");
}
