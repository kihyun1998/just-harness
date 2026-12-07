mod support;

use std::path::Path;

use just_harness::api::{ContentBlock, MessageParam, Role};
use just_harness::clearing::{CLEARED, clear_before};
use just_harness::compaction::compacted;
use just_harness::memory::ContextFile;
use just_harness::session::{
    FORMAT_VERSION, Prompt, SessionLog, SessionMeta, find_by_id, latest, load, new_id, sessions_dir,
};
use just_harness::tools::FileSeen;
use serde_json::json;

fn meta(id: &str) -> SessionMeta {
    SessionMeta {
        version: FORMAT_VERSION,
        id: id.into(),
        created: 1_761_700_000,
        cwd: "/work/project".into(),
        model: "claude-haiku-5-5".into(),
    }
}

fn text(role: Role, text: &str) -> MessageParam {
    MessageParam {
        role,
        content: vec![ContentBlock::text(text)],
    }
}

fn tool_call(id: &str) -> MessageParam {
    MessageParam {
        role: Role::Assistant,
        content: vec![
            ContentBlock(json!({ "type": "thinking", "thinking": "", "signature": "c2ln" })),
            ContentBlock(
                json!({ "type": "tool_use", "id": id, "name": "shell", "input": { "command": "ls" } }),
            ),
        ],
    }
}

/// Longer than the placeholder a clear puts in its place.
const LISTING: &str = "a.txt\nb.txt\nc.txt\nd.txt\ne.txt\nf.txt\ng.txt\nh.txt\ni.txt\nj.txt\nk.txt\nl.txt\nm.txt\nn.txt\n";

fn tool_result(id: &str) -> MessageParam {
    MessageParam {
        role: Role::User,
        content: vec![ContentBlock::tool_result(id, LISTING, false)],
    }
}

#[test]
fn a_session_reads_back_as_it_was_written() {
    let dir = tempfile::tempdir().unwrap();
    let messages = vec![
        text(Role::User, "list files"),
        tool_call("toolu_1"),
        tool_result("toolu_1"),
        text(Role::Assistant, "One file."),
    ];
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    for m in &messages {
        log.append(m).unwrap();
    }

    let loaded = load(log.path()).unwrap();

    assert_eq!(log.path(), dir.path().join("s1.jsonl"));
    assert_eq!(loaded.meta, meta("s1"));
    assert_eq!(loaded.history, messages);
    assert_eq!(loaded.skipped, 0);
    assert_eq!(loaded.repair, None);
}

#[test]
fn each_append_is_on_disk_before_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();

    let lines = std::fs::read_to_string(log.path()).unwrap().lines().count();

    assert_eq!(lines, 2);
}

#[test]
fn a_dropped_turn_stays_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    log.append(&text(Role::Assistant, "answer")).unwrap();
    log.append(&text(Role::User, "second")).unwrap();
    log.append(&tool_call("toolu_1")).unwrap();
    log.drop_to(2).unwrap();
    log.append(&text(Role::User, "third")).unwrap();

    let loaded = load(log.path()).unwrap();

    assert_eq!(
        loaded.history,
        vec![
            text(Role::User, "first"),
            text(Role::Assistant, "answer"),
            text(Role::User, "third")
        ]
    );
}

#[test]
fn a_clear_is_applied_again_on_load_where_it_was_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let mut history = vec![
        text(Role::User, "list files"),
        tool_call("toolu_1"),
        tool_result("toolu_1"),
        tool_call("toolu_2"),
        tool_result("toolu_2"),
        text(Role::Assistant, "Two files."),
    ];
    for m in &history {
        log.append(m).unwrap();
    }
    clear_before(&mut history, 4);
    log.record_clear(4).unwrap();
    let later = vec![text(Role::User, "again"), tool_call("toolu_3")];
    for m in &later {
        log.append(m).unwrap();
        history.push(m.clone());
    }

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history[2].content[0].0["content"], CLEARED);
    assert_eq!(loaded.history[4].content[0].0["content"], LISTING);
    // The thinking made after the clear is kept.
    assert_eq!(loaded.history[7].content[0].block_type(), "thinking");
    assert_eq!(loaded.history[..8], history[..]);
    assert_eq!(loaded.skipped, 0);
}

#[test]
fn a_compaction_replaces_the_history_with_its_summary_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    for m in [
        text(Role::User, "list files"),
        tool_call("toolu_1"),
        tool_result("toolu_1"),
        text(Role::Assistant, "One file."),
    ] {
        log.append(&m).unwrap();
    }
    log.record_compact("Listed the files: one.").unwrap();
    let mut expected = compacted("Listed the files: one.");
    for m in [
        text(Role::User, "again"),
        text(Role::Assistant, "Still one."),
    ] {
        log.append(&m).unwrap();
        expected.push(m);
    }

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history, expected);
    assert_eq!(loaded.skipped, 0);
}

#[test]
fn a_drop_after_a_compaction_counts_from_the_summary() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    log.append(&text(Role::Assistant, "answer")).unwrap();
    log.record_compact("Said hello.").unwrap();
    log.append(&text(Role::User, "second")).unwrap();
    log.append(&tool_call("toolu_1")).unwrap();
    log.drop_to(1).unwrap();

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history, compacted("Said hello."));
}

#[test]
fn a_turn_dropped_after_a_clear_leaves_the_cleared_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let mut history = vec![
        text(Role::User, "list files"),
        tool_call("toolu_1"),
        tool_result("toolu_1"),
        text(Role::Assistant, "One file."),
    ];
    for m in &history {
        log.append(m).unwrap();
    }
    clear_before(&mut history, 3);
    log.record_clear(3).unwrap();
    log.append(&text(Role::User, "again")).unwrap();
    log.append(&tool_call("toolu_2")).unwrap();
    log.drop_to(4).unwrap();

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history, history);
}

#[test]
fn a_second_clear_keeps_the_thinking_made_after_the_first_up_to_its_own_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let mut history = vec![
        text(Role::User, "list files"),
        tool_call("toolu_1"),
        tool_result("toolu_1"),
        tool_call("toolu_2"),
        tool_result("toolu_2"),
        text(Role::Assistant, "Two files."),
    ];
    for m in &history {
        log.append(m).unwrap();
    }
    clear_before(&mut history, 6);
    log.record_clear(6).unwrap();
    for m in [
        text(Role::User, "again"),
        tool_call("toolu_3"),
        tool_result("toolu_3"),
        text(Role::Assistant, "Three."),
    ] {
        log.append(&m).unwrap();
        history.push(m);
    }
    clear_before(&mut history, 10);
    log.record_clear(10).unwrap();

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history, history);
    assert_eq!(loaded.history[8].content[0].0["content"], CLEARED);
    // Made after the first clear, before the second one's change.
    assert_eq!(loaded.history[7].content[0].block_type(), "thinking");
    assert_eq!(loaded.history[3].content[0].block_type(), "tool_use");
}

#[test]
fn an_unanswered_tool_call_at_the_end_is_answered_as_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "list files")).unwrap();
    log.append(&tool_call("toolu_9")).unwrap();

    let loaded = load(log.path()).unwrap();

    let repair = MessageParam {
        role: Role::User,
        content: vec![ContentBlock(json!({
            "type": "tool_result", "tool_use_id": "toolu_9",
            "content": "No result: the session ended before this call's result was recorded, so it may or may not have run.", "is_error": true
        }))],
    };
    assert_eq!(loaded.repair, Some(repair.clone()));
    assert_eq!(loaded.history.len(), 3);
    assert_eq!(loaded.history[2], repair);
}

#[test]
fn a_cut_last_line_is_skipped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    log.append(&text(Role::Assistant, "answer")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"message\",\"message\":{\"role\":\"us");
    std::fs::write(&path, bytes).unwrap();

    let loaded = load(&path).unwrap();

    assert_eq!(loaded.skipped, 1);
    assert_eq!(
        loaded.history,
        vec![text(Role::User, "first"), text(Role::Assistant, "answer")]
    );
}

#[test]
fn a_reopened_session_appends_after_what_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);

    let mut again = SessionLog::open(&path).unwrap();
    again.append(&text(Role::Assistant, "answer")).unwrap();

    assert_eq!(
        load(&path).unwrap().history,
        vec![text(Role::User, "first"), text(Role::Assistant, "answer")]
    );
}

#[test]
fn a_file_that_does_not_start_with_session_meta_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[]}}\n",
    )
    .unwrap();

    let err = load(&path).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn create_refuses_to_overwrite_a_session() {
    let dir = tempfile::tempdir().unwrap();
    SessionLog::create(dir.path(), &meta("s1")).unwrap();

    assert!(SessionLog::create(dir.path(), &meta("s1")).is_err());
}

#[test]
fn sessions_are_kept_per_working_folder_under_home() {
    assert_eq!(
        sessions_dir(
            Path::new("/home/me"),
            Path::new("/Volumes/T7/GitHub/just-harness")
        ),
        Path::new("/home/me/.just-harness/sessions/-Volumes-T7-GitHub-just-harness")
    );
}

#[test]
fn latest_is_the_most_recently_written_session_of_this_folder() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(latest(root.path(), "/work/project").unwrap(), None);
    let base = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let mut other = meta("other");
    other.cwd = "/work-project".into();
    let dir = root.path().join("-work-project");
    for (m, age_secs) in [
        (meta("a"), 300),
        (meta("b"), 600),
        (meta("c"), 0),
        (other, 0),
    ] {
        let mut log = SessionLog::create(&dir, &m).unwrap();
        log.append(&text(Role::User, "hi")).unwrap();
        age(log.path(), base, age_secs);
    }
    std::fs::write(dir.join("notes.txt"), "not a session").unwrap();
    std::fs::write(dir.join("broken.jsonl"), "not json\n").unwrap();
    std::fs::write(root.path().join("stray.jsonl"), "not in a folder\n").unwrap();

    assert_eq!(
        latest(root.path(), "/work/project").unwrap(),
        Some(dir.join("c.jsonl"))
    );
    assert_eq!(
        latest(root.path(), "/work-project").unwrap(),
        Some(dir.join("other.jsonl"))
    );
}

fn age(path: &Path, base: std::time::SystemTime, secs: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(base - std::time::Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn latest_goes_by_the_folder_a_session_last_ran_in() {
    let root = tempfile::tempdir().unwrap();
    let base = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let started_a = root.path().join("-work-a");
    let mut stayed = SessionLog::create(&started_a, &meta("stayed")).unwrap();
    stayed.append(&text(Role::User, "hi")).unwrap();
    age(stayed.path(), base, 600);
    let mut moved = SessionLog::create(&started_a, &meta("moved")).unwrap();
    moved.append(&text(Role::User, "hi")).unwrap();
    moved.record_cwd("/work/b").unwrap();
    age(moved.path(), base, 0);

    assert_eq!(
        latest(root.path(), "/work/b").unwrap(),
        Some(started_a.join("moved.jsonl"))
    );
    assert_eq!(
        latest(root.path(), "/work/project").unwrap(),
        Some(started_a.join("stayed.jsonl"))
    );

    // The newest match wins across folders.
    let mut later = SessionLog::create(&root.path().join("-work-b"), &{
        let mut m = meta("later");
        m.cwd = "/work/b".into();
        m
    })
    .unwrap();
    later.append(&text(Role::User, "hi")).unwrap();
    age(later.path(), base, 0);
    age(moved.path(), base, 300);
    assert_eq!(
        latest(root.path(), "/work/b").unwrap(),
        Some(root.path().join("-work-b/later.jsonl"))
    );
    assert_eq!(
        latest(&root.path().join("missing"), "/work/b").unwrap(),
        None
    );
}

#[test]
fn an_id_is_found_here_first_then_in_exactly_one_other_folder() {
    let root = tempfile::tempdir().unwrap();
    let here = root.path().join("-work-here");
    let elsewhere = root.path().join("-work-elsewhere");
    let third = root.path().join("-work-third");
    for (dir, id) in [
        (&here, "s1"),
        (&elsewhere, "s1"),
        (&elsewhere, "s2"),
        (&third, "s3"),
        (&elsewhere, "s3"),
    ] {
        let mut log = SessionLog::create(dir, &meta(id)).unwrap();
        log.append(&text(Role::User, "hi")).unwrap();
    }
    SessionLog::create(&here, &meta("s4")).unwrap();
    let mut s4 = SessionLog::create(&elsewhere, &meta("s4")).unwrap();
    s4.append(&text(Role::User, "hi")).unwrap();

    assert_eq!(
        find_by_id(root.path(), &here, "s1"),
        Ok(here.join("s1.jsonl"))
    );
    assert_eq!(
        find_by_id(root.path(), &here, "s2"),
        Ok(elsewhere.join("s2.jsonl"))
    );
    let two = find_by_id(root.path(), &here, "s3").unwrap_err();
    assert!(two.starts_with("2 sessions named s3"), "{two}");
    // A file with no messages does not count.
    assert_eq!(
        find_by_id(root.path(), &here, "s4"),
        Ok(elsewhere.join("s4.jsonl"))
    );
    let none = find_by_id(root.path(), &here, "s9").unwrap_err();
    assert!(none.contains("s9"), "{none}");
}

#[test]
fn a_session_written_by_a_newer_format_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut newer = meta("s1");
    newer.version = FORMAT_VERSION + 1;
    let log = SessionLog::create(dir.path(), &newer).unwrap();

    let err = load(log.path()).unwrap_err();

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("newer"), "{err}");
}

#[test]
fn a_tool_call_left_unanswered_inside_the_history_cuts_it_there() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    log.append(&text(Role::Assistant, "answer")).unwrap();
    log.append(&text(Role::User, "list files")).unwrap();
    log.append(&tool_call("toolu_1")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{not json\n");
    std::fs::write(&path, bytes).unwrap();
    let mut log = SessionLog::open(&path).unwrap();
    log.append(&text(Role::Assistant, "One file.")).unwrap();

    let loaded = load(&path).unwrap();

    assert_eq!(loaded.skipped, 1);
    assert_eq!(loaded.cut_at, Some(3));
    assert_eq!(
        loaded.history,
        vec![
            text(Role::User, "first"),
            text(Role::Assistant, "answer"),
            text(Role::User, "list files")
        ]
    );
    assert_eq!(loaded.repair, None);
}

#[cfg(unix)]
#[test]
fn session_files_and_folders_are_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("sessions").join("x");
    let log = SessionLog::create(&dir, &meta("s1")).unwrap();

    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

    assert_eq!(mode(log.path()), 0o600);
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&home.path().join("sessions")), 0o700);
}

#[test]
fn new_ids_differ() {
    let (a, b) = (new_id(), new_id());
    assert!(!a.is_empty());
    assert_ne!(a, b);
}

#[tokio::test]
async fn a_resumed_session_with_a_dangling_call_sends_a_valid_next_request() {
    use just_harness::agent::{Agent, AllowAll};
    use just_harness::api::Client;
    use just_harness::tools::{ToolContext, builtin};
    use support::{FakeTransport, config, sent_body, text_reply};

    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "list files")).unwrap();
    log.append(&tool_call("toolu_9")).unwrap();
    let mut history = load(log.path()).unwrap().history;
    history.push(text(Role::User, "never mind, just say hi"));
    let transport = FakeTransport::new().respond(200, vec![&text_reply("hi", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        ToolContext::new(dir.path()).unwrap(),
    );

    agent
        .run_turn(&mut history, &mut (), &mut AllowAll)
        .await
        .unwrap();

    let messages = &sent_body(&transport, 0)["messages"];
    assert_eq!(messages.as_array().unwrap().len(), 4);
    assert_eq!(messages[1]["content"][1]["id"], "toolu_9");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_9");
    assert_eq!(messages[2]["content"][0]["is_error"], true);
    assert_eq!(messages[3]["content"][0]["text"], "never mind, just say hi");
}

#[test]
fn appending_after_a_cut_last_line_starts_a_new_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"message\",\"message\":{\"role\":\"us");
    std::fs::write(&path, bytes).unwrap();

    let mut again = SessionLog::open(&path).unwrap();
    again.append(&text(Role::User, "after the crash")).unwrap();
    let loaded = load(&path).unwrap();

    assert_eq!(loaded.skipped, 1);
    assert_eq!(
        loaded.history,
        vec![
            text(Role::User, "first"),
            text(Role::User, "after the crash")
        ]
    );
}

fn prompt(text: &str) -> Prompt {
    Prompt {
        system: vec![ContentBlock::text(text)],
        tools: vec![just_harness::api::Tool {
            name: "read_file".into(),
            description: format!("Reads a file. {text}"),
            input_schema: json!({ "type": "object" }),
            cache_control: None,
        }],
    }
}

#[test]
fn the_last_recorded_prompt_comes_back_and_a_compaction_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.record_prompt(&prompt("first")).unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    log.append(&text(Role::Assistant, "hello")).unwrap();
    assert_eq!(load(log.path()).unwrap().prompt, Some(prompt("first")));

    log.record_compact("Said hello.").unwrap();
    assert_eq!(load(log.path()).unwrap().prompt, Some(prompt("first")));
    log.record_prompt(&prompt("second")).unwrap();
    log.append(&text(Role::User, "again")).unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.prompt, Some(prompt("second")));
    assert_eq!(loaded.history.len(), 2);
    assert_eq!(loaded.skipped, 0);
}

#[test]
fn a_session_with_no_recorded_prompt_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    assert_eq!(load(log.path()).unwrap().prompt, None);
}

#[test]
fn the_folder_a_session_runs_in_is_its_meta_folder_until_a_move_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    assert_eq!(load(log.path()).unwrap().cwd, "/work/project");

    log.record_cwd("/work/other").unwrap();
    log.append(&text(Role::User, "again")).unwrap();
    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.cwd, "/work/other");
    assert_eq!(loaded.meta.cwd, "/work/project");
    assert_eq!(loaded.history.len(), 2);
    assert_eq!(loaded.skipped, 0);
}

#[test]
fn the_files_seen_read_back_through_drops_and_compactions_with_their_exact_times_and_hashes() {
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, UNIX_EPOCH};
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let recent = FileSeen {
        path: "/work/project/a.txt".into(),
        modified: UNIX_EPOCH + Duration::new(1_765_000_000, 123_456_789),
        hash: Some(u64::MAX),
        cut: false,
    };
    let old = FileSeen {
        path: "/work/project/old.txt".into(),
        modified: UNIX_EPOCH - Duration::new(86_400, 5),
        hash: None,
        cut: false,
    };
    let not_utf8 = FileSeen {
        path: std::ffi::OsStr::from_bytes(b"/work/project/\xff.txt").into(),
        modified: UNIX_EPOCH,
        hash: Some(1),
        cut: false,
    };
    log.append(&text(Role::User, "hi")).unwrap();
    log.record_seen(&recent).unwrap();
    log.record_seen(&not_utf8).unwrap();
    log.drop_to(0).unwrap();
    log.record_seen(&old).unwrap();
    log.record_compact("summary").unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.seen, [recent, old]);
    assert_eq!(loaded.skipped, 0);
    assert_eq!(records_of_type(log.path(), "seen"), 2);
}

#[test]
fn a_compact_record_forgets_the_reads_read_file_cut_short() {
    use std::time::UNIX_EPOCH;
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let seen = |path: &str, cut: bool| FileSeen {
        path: path.into(),
        modified: UNIX_EPOCH,
        hash: None,
        cut,
    };
    log.append(&text(Role::User, "hi")).unwrap();
    log.record_seen(&seen("/work/project/cut.txt", true))
        .unwrap();
    log.record_seen(&seen("/work/project/kept.txt", false))
        .unwrap();
    log.record_compact("summary").unwrap();
    log.record_seen(&seen("/work/project/after.txt", true))
        .unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(
        loaded.seen,
        [
            seen("/work/project/kept.txt", false),
            seen("/work/project/after.txt", true)
        ]
    );
    assert_eq!(loaded.skipped, 0);
}

fn records_of_type(path: &Path, kind: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["type"] == kind)
        .count()
}

#[test]
fn a_sessions_folder_that_cannot_be_read_is_an_error_for_continue() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let locked = root.path().join("sessions");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = latest(&locked, "/work/project");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(result.is_err());
}

fn file_call(id: &str, name: &str, path: &str) -> MessageParam {
    MessageParam {
        role: Role::Assistant,
        content: vec![ContentBlock(
            json!({ "type": "tool_use", "id": id, "name": name, "input": { "path": path } }),
        )],
    }
}

#[test]
fn the_files_touched_survive_a_compaction_a_drop_and_a_move() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.append(&file_call("a", "read_file", "before_compact.rs"))
        .unwrap();
    log.append(&tool_result("a")).unwrap();
    log.record_compact("the summary").unwrap();

    log.append(&text(Role::User, "edit it")).unwrap();
    log.append(&file_call("b", "edit_file", "before_drop.rs"))
        .unwrap();
    log.append(&tool_result("b")).unwrap();
    log.drop_to(1).unwrap();

    log.record_cwd("/moved").unwrap();
    log.append(&file_call("c", "read_file", "after_move.rs"))
        .unwrap();
    log.append(&tool_result("c")).unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(
        loaded.touched.paths(),
        [
            Path::new("/work/project/before_compact.rs"),
            Path::new("/work/project/before_drop.rs"),
            Path::new("/moved/after_move.rs"),
        ]
    );
}

fn context_file(path: &str, text: &str) -> ContextFile {
    ContextFile {
        path: path.into(),
        text: text.into(),
    }
}

#[test]
fn a_session_with_no_context_record_has_no_earlier_copies() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    assert_eq!(load(log.path()).unwrap().context, None);
}

#[test]
fn the_last_context_record_comes_back_without_entering_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "first")])
        .unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "second")])
        .unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(
        loaded.context,
        Some(vec![context_file("/w/CLAUDE.md", "second")])
    );
    assert_eq!(loaded.history, [text(Role::User, "hi")]);
    assert_eq!(loaded.skipped, 0);
}

#[test]
fn no_files_in_a_context_record_are_still_earlier_copies() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.record_context(&[]).unwrap();
    assert_eq!(load(log.path()).unwrap().context, Some(vec![]));
}

#[test]
fn a_compaction_leaves_no_earlier_copies_until_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "before")])
        .unwrap();
    log.record_compact("the summary").unwrap();
    assert_eq!(load(log.path()).unwrap().context, None);

    log.record_context(&[context_file("/w/CLAUDE.md", "after")])
        .unwrap();
    assert_eq!(
        load(log.path()).unwrap().context,
        Some(vec![context_file("/w/CLAUDE.md", "after")])
    );
}

#[test]
fn an_unreadable_context_record_is_skipped_and_keeps_the_copies_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "good")])
        .unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"context\",\"files\":\"not a list\"}\n");
    std::fs::write(&path, bytes).unwrap();

    let loaded = load(&path).unwrap();
    assert_eq!(loaded.skipped, 1);
    assert_eq!(
        loaded.context,
        Some(vec![context_file("/w/CLAUDE.md", "good")])
    );
}

#[test]
fn a_drop_past_the_message_a_context_record_followed_clears_the_copies() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.append(&text(Role::User, "hi")).unwrap();
    log.append(&text(Role::User, "the update")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "rule")])
        .unwrap();

    log.append(&text(Role::User, "a turn")).unwrap();
    log.drop_to(2).unwrap();
    assert!(
        load(log.path()).unwrap().context.is_some(),
        "the update is still in the history"
    );

    log.drop_to(1).unwrap();
    assert_eq!(load(log.path()).unwrap().context, None);
}

#[test]
fn a_cut_past_the_message_a_context_record_followed_clears_the_copies() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.append(&tool_call("a")).unwrap();
    log.append(&text(Role::User, "no result for the call"))
        .unwrap();
    log.append(&text(Role::User, "the update")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "rule")])
        .unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.cut_at, Some(0));
    assert_eq!(loaded.context, None);
}

#[test]
fn a_cut_before_a_later_context_record_keeps_the_copies_it_leaves_standing() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    log.append(&text(Role::User, "the context")).unwrap();
    log.record_context(&[context_file("/w/CLAUDE.md", "rule")])
        .unwrap();
    log.append(&tool_call("a")).unwrap();
    log.append(&text(Role::User, "no result for the call"))
        .unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.cut_at, Some(1));
    assert!(loaded.context.is_some());
}

#[test]
fn a_result_carrying_an_image_reads_back_as_it_was_written_and_clears() {
    let dir = tempfile::tempdir().unwrap();
    let image = ContentBlock(json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": "x".repeat(200) },
    }));
    let messages = vec![
        text(Role::User, "look"),
        tool_call("toolu_1"),
        MessageParam {
            role: Role::User,
            content: vec![
                ContentBlock::tool_result_blocks("toolu_1", vec![image], false),
                ContentBlock::text("[Image: original 4000x3000, displayed at 2000x1500.]"),
            ],
        },
        text(Role::Assistant, "Seen."),
    ];
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    for message in &messages {
        log.append(message).unwrap();
    }

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.history, messages);
    assert_eq!(loaded.skipped, 0);
    assert_eq!(loaded.cut_at, None);

    log.record_clear(3).unwrap();
    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.history[2].content[0].0["content"], json!(CLEARED));
    assert_eq!(loaded.history[2].content[1], messages[2].content[1]);
}

#[test]
fn a_removed_block_stays_removed_on_load_with_the_thinking_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let image = ContentBlock(json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": "ZGF0YQ==" },
    }));
    let mut messages = vec![
        text(Role::User, "look"),
        tool_call("toolu_1"),
        MessageParam {
            role: Role::User,
            content: vec![ContentBlock::tool_result_blocks(
                "toolu_1",
                vec![image],
                false,
            )],
        },
        tool_call("toolu_2"),
    ];
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    for message in &messages {
        log.append(message).unwrap();
    }
    let removed =
        just_harness::clearing::remove_newest_block(&mut messages, "image", "gone").unwrap();
    log.record_block_removed(&removed).unwrap();
    log.append(&tool_result("toolu_2")).unwrap();
    messages.push(tool_result("toolu_2"));

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.history, messages);
    assert_eq!(loaded.skipped, 0);
    assert_eq!(
        loaded.history[2].content[0].0["content"][0],
        json!({ "type": "text", "text": "gone" })
    );
    assert_eq!(
        loaded.history[3].content[0].block_type(),
        "tool_use",
        "thinking after it went"
    );
    assert_eq!(
        loaded.history[1].content[0].block_type(),
        "thinking",
        "thinking before it stayed"
    );
}

#[test]
fn a_file_of_the_format_before_removed_blocks_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let mut old = meta("s");
    old.version = 6;
    let mut log = SessionLog::create(dir.path(), &old).unwrap();
    log.append(&text(Role::User, "hello")).unwrap();

    assert_eq!(load(log.path()).unwrap().history.len(), 1);
    assert_eq!(FORMAT_VERSION, 8);
}

#[test]
fn a_file_of_the_format_before_seen_records_still_loads_with_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut old = meta("s");
    old.version = 7;
    let mut log = SessionLog::create(dir.path(), &old).unwrap();
    log.append(&text(Role::User, "hello")).unwrap();

    let loaded = load(log.path()).unwrap();
    assert_eq!(loaded.history.len(), 1);
    assert_eq!(loaded.seen, []);
}

#[test]
fn a_removed_image_is_remembered_as_refused_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let image = json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": "ZGF0YQ==" },
    });
    let mut messages = vec![
        text(Role::User, "look"),
        tool_call("toolu_1"),
        MessageParam {
            role: Role::User,
            content: vec![ContentBlock::tool_result_blocks(
                "toolu_1",
                vec![ContentBlock(image.clone())],
                false,
            )],
        },
    ];
    let mut log = SessionLog::create(dir.path(), &meta("s")).unwrap();
    for message in &messages {
        log.append(message).unwrap();
    }
    let removed =
        just_harness::clearing::remove_newest_block(&mut messages, "image", "gone").unwrap();
    assert_eq!(removed.old, Some(image.clone()));
    log.record_block_removed(&removed).unwrap();

    let loaded = load(log.path()).unwrap();

    assert_eq!(loaded.touched.refused(), ["ZGF0YQ=="]);
}

#[test]
fn a_session_file_held_by_one_log_is_refused_to_another() {
    let dir = tempfile::tempdir().unwrap();
    let created = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    let path = created.path().to_path_buf();

    let err = SessionLog::open(&path)
        .err()
        .expect("a second open of a created file");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

    drop(created);
    let opened = SessionLog::open(&path).unwrap();
    let err = SessionLog::open(&path)
        .err()
        .expect("a second open of an opened file");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    drop(opened);
}

#[test]
fn a_resume_refused_while_the_holder_runs_a_tool_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    holder.append(&text(Role::User, "list files")).unwrap();
    holder.append(&tool_call("toolu_1")).unwrap();
    let before = std::fs::read(holder.path()).unwrap();

    let err = SessionLog::resume(holder.path())
        .err()
        .expect("a resume of a held file");

    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    assert!(err.to_string().contains("s1.jsonl"), "{err}");
    assert_eq!(std::fs::read(holder.path()).unwrap(), before);
}

#[test]
fn a_resume_records_the_repair_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "list files")).unwrap();
    log.append(&tool_call("toolu_1")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);

    let (resumed, loaded) = SessionLog::resume(&path).unwrap();
    drop(resumed);

    assert!(loaded.repair.is_some());
    let again = load(&path).unwrap();
    assert_eq!(again.repair, None);
    assert_eq!(again.history, loaded.history);
}

#[test]
fn a_resume_records_the_cut_as_a_drop() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "list files")).unwrap();
    log.append(&tool_call("toolu_1")).unwrap();
    log.append(&text(Role::User, "never mind")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);

    let (resumed, loaded) = SessionLog::resume(&path).unwrap();
    drop(resumed);

    assert_eq!(loaded.cut_at, Some(1));
    let again = load(&path).unwrap();
    assert_eq!(again.cut_at, None);
    assert_eq!(again.history, vec![text(Role::User, "list files")]);
}

#[test]
fn a_resume_of_a_file_that_is_not_a_session_leaves_it_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, b"my notes").unwrap();

    let err = SessionLog::resume(&path)
        .err()
        .expect("a resume of a file that is not a session");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read(&path).unwrap(), b"my notes");
}

#[test]
fn a_resume_of_a_newer_format_leaves_the_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s1.jsonl");
    let mut newer = serde_json::to_value(meta("s1")).unwrap();
    newer["type"] = json!("session");
    newer["version"] = json!(FORMAT_VERSION + 1);
    let mut bytes = serde_json::to_vec(&newer).unwrap();
    bytes.extend_from_slice(b"\n{\"type\":\"message\",\"message\":{\"role\":\"us");
    std::fs::write(&path, &bytes).unwrap();

    let err = SessionLog::resume(&path)
        .err()
        .expect("a resume of a newer format");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("newer"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_resume_after_a_cut_last_line_appends_on_a_new_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = SessionLog::create(dir.path(), &meta("s1")).unwrap();
    log.append(&text(Role::User, "first")).unwrap();
    let path = log.path().to_path_buf();
    drop(log);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"type\":\"message\",\"message\":{\"role\":\"us");
    std::fs::write(&path, bytes).unwrap();

    let (mut resumed, loaded) = SessionLog::resume(&path).unwrap();
    resumed
        .append(&text(Role::User, "after the crash"))
        .unwrap();
    drop(resumed);

    assert_eq!(loaded.skipped, 1);
    assert_eq!(
        load(&path).unwrap().history,
        vec![
            text(Role::User, "first"),
            text(Role::User, "after the crash")
        ]
    );
}
