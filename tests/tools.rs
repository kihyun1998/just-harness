//! The built-in tools, driven through the agent loop: a scripted reply calls
//! the tool, and the result is read from the next request.

mod support;

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use just_harness::agent::{Agent, AllowAll};
use just_harness::api::Client;
use just_harness::tools::{ToolContext, builtin, content_hash};
use serde_json::{Value, json};
use support::{FakeTransport, config, sent_body, text_reply, tool_reply, user};

/// Runs `name` with `input` in `root` and returns the result's content and
/// whether it was an error.
async fn call(root: &Path, name: &str, input: Value) -> (String, bool) {
    call_in(&ToolContext::new(root).unwrap(), name, input).await
}

async fn call_in(context: &ToolContext, name: &str, input: Value) -> (String, bool) {
    let transport = FakeTransport::new()
        .respond(
            200,
            vec![&tool_reply(&[("toolu_1", name, input)], "tool_use")],
        )
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context.clone(),
    );
    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut AllowAll)
        .await
        .unwrap();
    let result = &sent_body(&transport, 1)["messages"][2]["content"][0];
    (
        result["content"].as_str().unwrap().to_string(),
        result["is_error"].as_bool().unwrap_or(false),
    )
}

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn age(root: &Path, path: &str) {
    std::fs::File::options()
        .write(true)
        .open(root.join(path))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
}

#[tokio::test]
async fn read_file_numbers_lines_and_honours_offset_and_limit() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "src/a.txt", "one\ntwo\nthree\nfour\n");

    let (whole, err) = call(dir.path(), "read_file", json!({ "path": "src/a.txt" })).await;
    assert!(!err, "{whole}");
    assert_eq!(
        whole,
        "     1\tone\n     2\ttwo\n     3\tthree\n     4\tfour"
    );

    let (part, _) = call(
        dir.path(),
        "read_file",
        json!({ "path": "src/a.txt", "offset": 2, "limit": 2 }),
    )
    .await;
    assert_eq!(
        part,
        "     2\ttwo\n     3\tthree\n[lines 2-3 of 4; more from offset 4]"
    );
}

#[tokio::test]
async fn file_tools_refuse_paths_outside_the_working_folder() {
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), "secret.txt", "secret");
    write(outer.path(), "work/inside.txt", "inside");
    let root = outer.path().join("work");
    std::os::unix::fs::symlink(outer.path().join("secret.txt"), root.join("link.txt")).unwrap();
    let absolute_inside = root.canonicalize().unwrap().join("inside.txt");

    for path in [
        "../secret.txt",
        outer.path().join("secret.txt").to_str().unwrap(),
        "link.txt",
        "sub/../../secret.txt",
    ] {
        let (out, err) = call(&root, "read_file", json!({ "path": path })).await;
        assert!(
            err && out.contains("outside the working folder"),
            "{path}: {out}"
        );
        assert!(
            !out.contains("secret\n") && out != "     1\tsecret",
            "{path}: {out}"
        );
    }
    let (out, err) = call(
        &root,
        "read_file",
        json!({ "path": absolute_inside.to_str().unwrap() }),
    )
    .await;
    assert!(!err, "{out}");
    assert_eq!(out, "     1\tinside");
}

#[tokio::test]
async fn read_file_reports_a_missing_file_as_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "nope.txt" })).await;
    assert!(err);
    assert!(out.starts_with("nope.txt: "), "{out}");
}

#[tokio::test]
async fn edit_file_replaces_exactly_one_match() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "fn a() {}\nfn b() {}\n");

    let (out, err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "fn b() {}", "new_string": "fn b() { a() }" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        "fn a() {}\nfn b() { a() }\n"
    );
}

#[tokio::test]
async fn edit_file_refuses_zero_or_several_matches_and_leaves_the_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let original = "let x = 1;\nlet y = 2;\nlet x = 1;\n";
    write(dir.path(), "a.rs", original);

    let (none, none_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "let z", "new_string": "q" }),
    )
    .await;
    let (many, many_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "let x = 1;", "new_string": "q" }),
    )
    .await;

    assert!(none_err && none.contains("not found"), "{none}");
    assert!(
        many_err
            && many.contains("2 matches")
            && many.contains("line 1")
            && many.contains("line 3"),
        "{many}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        original
    );
}

#[tokio::test]
async fn edit_file_names_replace_all_for_several_matches_and_replaces_every_one_with_it() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "let x = 1;\nlet y = 2;\nlet x = 1;\n");

    let (many, many_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "let x = 1;", "new_string": "let x = 3;" }),
    )
    .await;
    let unchanged = std::fs::read_to_string(dir.path().join("a.rs")).unwrap();
    let (all, all_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "let x = 1;", "new_string": "let x = 3;", "replace_all": true }),
    )
    .await;

    assert!(many_err && many.contains("`replace_all`"), "{many}");
    assert_eq!(unchanged, "let x = 1;\nlet y = 2;\nlet x = 1;\n");
    assert!(!all_err, "{all}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        "let x = 3;\nlet y = 2;\nlet x = 3;\n"
    );
}

#[tokio::test]
async fn edit_file_refuses_an_old_string_equal_to_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "let x = 1;\n");
    age(dir.path(), "a.rs");
    let before = std::fs::metadata(dir.path().join("a.rs"))
        .unwrap()
        .modified()
        .unwrap();

    let (out, err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "a.rs", "old_string": "x = 1", "new_string": "x = 1" }),
    )
    .await;

    assert!(err, "{out}");
    assert_eq!(
        out,
        "a.rs: no changes to make: `old_string` and `new_string` are exactly the same"
    );
    let after = std::fs::metadata(dir.path().join("a.rs"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn edit_file_matches_straight_quotes_to_curly_ones_and_writes_the_files_kind() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "both.txt",
        "say \u{201C}hello\u{201D} and don\u{2019}t \u{2018}go\u{2019} now\n",
    );
    write(dir.path(), "double.txt", "a \u{201C}b\u{201D} c\n");
    write(dir.path(), "single.txt", "x \u{2018}y\u{2019} z\n");
    write(dir.path(), "start.txt", "\u{201C}a\u{201D} b\n");
    write(dir.path(), "straight.txt", "it's \"x\"\n");
    let edits = [
        (
            "both.txt",
            "say \"hello\" and don't 'go' now",
            "say \"bye\" and won't 'stay' (x) \"y\" it's",
            "say \u{201C}bye\u{201D} and won\u{2019}t \u{2018}stay\u{2019} (x) \u{201C}y\u{201D} it\u{2019}s\n",
        ),
        (
            "double.txt",
            "a \"b\" c",
            "a \"d\" it's 'e' \"f\"",
            "a \u{201C}d\u{201D} it's 'e' \u{201C}f\u{201D}\n",
        ),
        (
            "single.txt",
            "x 'y' z",
            "x 'w' \"v\" don't",
            "x \u{2018}w\u{2019} \"v\" don\u{2019}t\n",
        ),
        ("start.txt", "\"a\" b", "\"c\" b", "\u{201C}c\u{201D} b\n"),
        (
            "straight.txt",
            "it\u{2019}s \u{201C}x\u{201D}",
            "it\u{2019}s \u{201C}y\u{201D} 'z'",
            "it\u{2019}s \u{201C}y\u{201D} 'z'\n",
        ),
    ];

    for (path, old, new, written) in edits {
        let (out, err) = call(
            dir.path(),
            "edit_file",
            json!({ "path": path, "old_string": old, "new_string": new }),
        )
        .await;

        assert!(!err, "{path}: {out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            written,
            "{path}"
        );
    }
}

#[tokio::test]
async fn edit_file_with_an_empty_old_string_fills_a_file_of_only_whitespace() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "blank.py", " \n\t\n");

    let (out, err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "blank.py", "old_string": "", "new_string": "print(1)\n" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("blank.py")).unwrap(),
        "print(1)\n"
    );
}

#[tokio::test]
async fn edit_file_refuses_a_folder_a_pipe_and_a_file_that_is_not_utf8_as_write_file_does() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("folder")).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(dir.path().join("pipe.txt"))
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::write(dir.path().join("legacy.txt"), b"caf\xe9\n").unwrap();

    for (path, old) in [
        ("folder", ""),
        ("folder", "x"),
        ("pipe.txt", ""),
        ("pipe.txt", "x"),
    ] {
        let (out, err) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            call(
                dir.path(),
                "edit_file",
                json!({ "path": path, "old_string": old, "new_string": "new" }),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{path} with {old:?} blocked"));

        assert!(err, "{path}: {out}");
        assert_eq!(
            out,
            format!("{path}: not a regular file, so nothing was written")
        );
    }
    let (out, err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "legacy.txt", "old_string": "caf", "new_string": "tea" }),
    )
    .await;
    assert!(err, "{out}");
    assert_eq!(
        out,
        "legacy.txt: not UTF-8 text, so nothing was written. edit_file writes UTF-8 and does \
         not convert a file's encoding: change the file with `shell` in its own encoding, or \
         delete it first to replace it with UTF-8 text"
    );
    assert_eq!(
        std::fs::read(dir.path().join("legacy.txt")).unwrap(),
        b"caf\xe9\n"
    );
}

#[tokio::test]
async fn edit_file_on_a_file_changed_since_it_was_read_applies_with_a_note_or_says_so() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "one\ntwo\n");
    write(dir.path(), "b.txt", "a\na\n");
    write(dir.path(), "unread.txt", "one\n");
    let context = ToolContext::new(dir.path()).unwrap();
    for path in ["a.txt", "b.txt"] {
        age(dir.path(), path);
        let (out, err) = call_in(&context, "read_file", json!({ "path": path })).await;
        assert!(!err, "{out}");
    }
    write(dir.path(), "a.txt", "one\ntwo\nthree\n");
    write(dir.path(), "b.txt", "a\na\nb\n");
    age(dir.path(), "unread.txt");
    write(dir.path(), "unread.txt", "one\ntwo\n");

    let (gone, gone_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "a.txt", "old_string": "four", "new_string": "4" }),
    )
    .await;
    let (twice, twice_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "b.txt", "old_string": "a", "new_string": "c" }),
    )
    .await;
    let (one, one_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "a.txt", "old_string": "three", "new_string": "3" }),
    )
    .await;
    let (all, all_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "b.txt", "old_string": "a", "new_string": "c", "replace_all": true }),
    )
    .await;
    let (unread, unread_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "unread.txt", "old_string": "two", "new_string": "2" }),
    )
    .await;

    let modified = "modified since it was read, either by the user or by a linter. Read it \
                    again before attempting to write it.";
    let note = " (note: the file had been modified on disk since you last read it \u{2014} the \
                edit applied cleanly, but the file contains other changes not in your context. \
                Read it before edits that depend on surrounding content.)";
    assert!(gone_err, "{gone}");
    assert_eq!(gone, format!("a.txt: {modified}"));
    assert!(twice_err, "{twice}");
    assert_eq!(twice, format!("b.txt: {modified}"));
    assert!(!one_err, "{one}");
    assert_eq!(one, format!("Edited a.txt (1 lines -> 1 lines){note}"));
    assert!(!all_err, "{all}");
    assert!(all.ends_with(note), "{all}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "one\ntwo\n3\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "c\nc\nb\n"
    );
    assert!(!unread_err, "{unread}");
    assert_eq!(unread, "Edited unread.txt (1 lines -> 1 lines)");
}

#[tokio::test]
async fn a_files_own_edits_and_writes_count_as_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "one\ntwo\n");
    age(dir.path(), "a.txt");
    let context = ToolContext::new(dir.path()).unwrap();
    let (out, err) = call_in(&context, "read_file", json!({ "path": "a.txt" })).await;
    assert!(!err, "{out}");

    let (first, _) = call_in(
        &context,
        "edit_file",
        json!({ "path": "a.txt", "old_string": "one", "new_string": "ONE" }),
    )
    .await;
    let (second, second_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "a.txt", "old_string": "two", "new_string": "TWO" }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let (written, written_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "a.txt", "content": "new\n" }),
    )
    .await;
    let (third, third_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "a.txt", "old_string": "new", "new_string": "NEW" }),
    )
    .await;

    assert_eq!(first, "Edited a.txt (1 lines -> 1 lines)");
    assert!(!second_err, "{second}");
    assert_eq!(second, "Edited a.txt (1 lines -> 1 lines)");
    assert!(!written_err, "{written}");
    assert!(!third_err, "{third}");
    assert_eq!(third, "Edited a.txt (1 lines -> 1 lines)");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "NEW\n"
    );
}

#[tokio::test]
async fn a_file_rewritten_with_the_same_content_is_unchanged_after_a_whole_read_or_a_write_only() {
    let dir = tempfile::tempdir().unwrap();
    let long: String = (1..=2001).map(|i| format!("{i}\n")).collect();
    let notebook =
        json!({ "cells": [], "metadata": {}, "nbformat": 4, "nbformat_minor": 5 }).to_string();
    let files = [
        ("whole.txt", "one\ntwo\n"),
        ("limit.txt", "one\ntwo\n"),
        ("first.txt", "one\ntwo\n"),
        ("short.txt", "one\ntwo\n"),
        ("part.txt", "one\ntwo\n"),
        ("empty.txt", ""),
        ("to-crlf.txt", "one\ntwo\n"),
        ("to-lf.txt", "one\r\ntwo\r\n"),
        ("long.txt", long.as_str()),
        ("book.ipynb", notebook.as_str()),
        ("filled.txt", " \n"),
        ("edited.txt", "a\n"),
    ];
    for (path, content) in files {
        write(dir.path(), path, content);
        age(dir.path(), path);
    }
    let context = ToolContext::new(dir.path()).unwrap();
    for (tool, input) in [
        ("read_file", json!({ "path": "whole.txt" })),
        ("read_file", json!({ "path": "limit.txt", "limit": 5 })),
        ("read_file", json!({ "path": "first.txt", "offset": 1 })),
        ("read_file", json!({ "path": "short.txt", "limit": 1 })),
        ("read_file", json!({ "path": "part.txt", "offset": 2 })),
        ("read_file", json!({ "path": "empty.txt", "limit": 5 })),
        ("read_file", json!({ "path": "to-crlf.txt" })),
        ("read_file", json!({ "path": "to-lf.txt" })),
        ("read_file", json!({ "path": "long.txt" })),
        ("read_file", json!({ "path": "book.ipynb" })),
        (
            "write_file",
            json!({ "path": "own.txt", "content": "mine\n" }),
        ),
        (
            "edit_file",
            json!({ "path": "filled.txt", "old_string": "", "new_string": "f\n" }),
        ),
        (
            "edit_file",
            json!({ "path": "edited.txt", "old_string": "a", "new_string": "b" }),
        ),
    ] {
        let (out, err) = call_in(&context, tool, input).await;
        assert!(!err, "{out}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    for (path, content) in files {
        let content = match path {
            "filled.txt" => "f\n",
            "edited.txt" => "b\n",
            "to-crlf.txt" => "one\r\ntwo\r\n",
            "to-lf.txt" => "one\ntwo\n",
            _ => content,
        };
        write(dir.path(), path, content);
    }
    write(dir.path(), "own.txt", "mine\n");

    let (edit, edit_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "whole.txt", "old_string": "one", "new_string": "1" }),
    )
    .await;
    assert!(!edit_err, "{edit}");
    assert_eq!(edit, "Edited whole.txt (1 lines -> 1 lines)");
    let mut refused = Vec::new();
    for path in [
        "limit.txt",
        "first.txt",
        "short.txt",
        "part.txt",
        "empty.txt",
        "to-crlf.txt",
        "to-lf.txt",
        "long.txt",
        "book.ipynb",
        "own.txt",
        "filled.txt",
        "edited.txt",
    ] {
        let (out, err) = call_in(
            &context,
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;
        if err {
            assert!(
                out.starts_with(&format!("{path}: modified since it was read")),
                "{out}"
            );
            refused.push(path);
        }
    }
    assert_eq!(refused, ["short.txt", "part.txt", "long.txt"]);
}

#[test]
fn the_content_hash_is_fnv_1a_64() {
    assert_eq!(content_hash(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(content_hash(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(content_hash(b"foobar"), 0x8594_4171_f739_67e8);
    assert_eq!(content_hash(b"a\r\nb\r\n"), content_hash(b"a\nb\n"));
    assert_ne!(content_hash(b"a\rb"), content_hash(b"ab"));
    assert_ne!(content_hash(b"a\rb"), content_hash(b"a\nb"));
}

#[tokio::test]
async fn edit_file_refuses_a_path_outside_the_working_folder() {
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), "other.rs", "keep");
    std::fs::create_dir(outer.path().join("work")).unwrap();

    let (out, err) = call(
        &outer.path().join("work"),
        "edit_file",
        json!({ "path": "../other.rs", "old_string": "keep", "new_string": "gone" }),
    )
    .await;

    assert!(err && out.contains("outside the working folder"), "{out}");
    assert_eq!(
        std::fs::read_to_string(outer.path().join("other.rs")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn edit_file_with_an_empty_old_string_creates_a_new_file_only() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "exists.txt", "keep");

    let (created, created_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "new/b.txt", "old_string": "", "new_string": "hello\n" }),
    )
    .await;
    let (exists, exists_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "exists.txt", "old_string": "", "new_string": "x" }),
    )
    .await;

    assert!(!created_err, "{created}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new/b.txt")).unwrap(),
        "hello\n"
    );
    assert!(exists_err && exists.contains("exists"), "{exists}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("exists.txt")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn shell_reports_exit_code_stdout_and_stderr_from_the_working_folder() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "marker.txt", "");

    let (out, err) = call(
        dir.path(),
        "shell",
        json!({ "command": "ls; echo oops >&2; exit 3" }),
    )
    .await;

    assert!(
        !err,
        "a non-zero exit is a result, not a tool failure: {out}"
    );
    assert_eq!(
        out,
        "exit code: 3\n--- stdout ---\nmarker.txt\n--- stderr ---\noops"
    );
}

#[tokio::test]
async fn shell_kills_the_whole_command_at_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let marker = "sleep 37.25";
    let alive = || {
        std::process::Command::new("pgrep")
            .args(["-f", marker])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!alive(), "a `{marker}` process is already running");

    let (out, err) = call(
        dir.path(),
        "shell",
        json!({ "command": format!("{marker} | cat"), "timeout_secs": 1 }),
    )
    .await;

    assert!(err && out.contains("timed out after 1 s"), "{out}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!alive(), "`{marker}` outlived the timeout");
}

#[tokio::test]
async fn shell_timeout_leaves_processes_outside_the_command_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut bystander = std::process::Command::new("sleep")
        .arg("40.25")
        .spawn()
        .unwrap();

    let (out, err) = call(
        dir.path(),
        "shell",
        json!({ "command": "sleep 39.25", "timeout_secs": 1 }),
    )
    .await;

    std::thread::sleep(std::time::Duration::from_millis(300));
    let survived = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(err && out.contains("timed out after 1 s"), "{out}");
    assert!(survived, "a process outside the command's group was killed");
}

#[tokio::test]
async fn shell_keeps_the_end_of_long_output_and_says_so() {
    let dir = tempfile::tempdir().unwrap();

    let (out, _) = call(dir.path(), "shell", json!({ "command": "seq 1 5000" })).await;

    let stdout = out.split("--- stdout ---\n").nth(1).unwrap();
    assert!(
        stdout.starts_with(
            "[output truncated: 5000 lines, 23893 bytes; showing the last 2000 lines]\n3001\n3002\n"
        ),
        "{stdout:.120}"
    );
    assert!(stdout.ends_with("\n4999\n5000"));
    assert!(!stdout.contains("\n3000\n"));
}

#[tokio::test]
async fn search_finds_lines_by_regex_and_skips_ignored_and_hidden_files() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".gitignore", "target/\n");
    write(dir.path(), "src/a.rs", "fn main() {}\nfn helper() {}\n");
    write(dir.path(), "src/b.rs", "// fn nothing\n");
    write(dir.path(), "target/gen.rs", "fn generated() {}\n");
    write(dir.path(), ".env", "fn secret() {}\n");

    let (out, err) = call(dir.path(), "search", json!({ "pattern": "^fn \\w+" })).await;

    assert!(!err, "{out}");
    assert_eq!(out, "src/a.rs:1:fn main() {}\nsrc/a.rs:2:fn helper() {}");
}

#[tokio::test]
async fn search_lists_files_by_glob_under_a_path() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "src/a.rs", "");
    write(dir.path(), "src/deep/b.rs", "");
    write(dir.path(), "src/c.txt", "");
    write(dir.path(), "docs/d.rs", "");

    let (out, err) = call(
        dir.path(),
        "search",
        json!({ "glob": "**/*.rs", "path": "src" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(out, "src/a.rs\nsrc/deep/b.rs");
}

#[tokio::test]
async fn search_combines_pattern_and_glob_and_reports_no_matches() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "todo: rust\n");
    write(dir.path(), "a.md", "todo: docs\n");

    let (both, _) = call(
        dir.path(),
        "search",
        json!({ "pattern": "todo", "glob": "*.md" }),
    )
    .await;
    let (none, none_err) = call(dir.path(), "search", json!({ "pattern": "absent" })).await;

    assert_eq!(both, "a.md:1:todo: docs");
    assert!(!none_err);
    assert_eq!(
        none,
        "no matches (hidden files and paths in .gitignore are not searched)"
    );
}

#[tokio::test]
async fn search_rejects_a_bad_regex_and_a_path_outside_the_working_folder() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::create_dir(outer.path().join("work")).unwrap();
    let root = outer.path().join("work");

    let (bad, bad_err) = call(&root, "search", json!({ "pattern": "(" })).await;
    let (outside, outside_err) =
        call(&root, "search", json!({ "pattern": "x", "path": ".." })).await;
    let (neither, neither_err) = call(&root, "search", json!({})).await;

    assert!(bad_err && bad.contains("regex"), "{bad}");
    assert!(
        outside_err && outside.contains("outside the working folder"),
        "{outside}"
    );
    assert!(
        neither_err && neither.contains("`pattern` or `glob`"),
        "{neither}"
    );
}

#[tokio::test]
async fn a_glob_without_a_slash_matches_names_and_one_with_a_slash_matches_paths() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "top.md", "");
    write(dir.path(), "docs/nested.md", "");
    write(dir.path(), "src/a.rs", "");
    write(dir.path(), "src/deep/b.rs", "");

    let (by_name, _) = call(dir.path(), "search", json!({ "glob": "*.md" })).await;
    let (by_path, _) = call(dir.path(), "search", json!({ "glob": "src/*.rs" })).await;

    assert_eq!(by_name, "docs/nested.md\ntop.md");
    assert_eq!(by_path, "src/a.rs");
}

#[tokio::test]
async fn a_dangling_symlink_cannot_lead_a_new_file_outside() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::create_dir(outer.path().join("work")).unwrap();
    let root = outer.path().join("work");
    std::os::unix::fs::symlink(outer.path().join("planted.txt"), root.join("link.txt")).unwrap();

    let (out, err) = call(
        &root,
        "edit_file",
        json!({ "path": "link.txt", "old_string": "", "new_string": "x" }),
    )
    .await;

    assert!(err, "{out}");
    assert!(
        !outer.path().join("planted.txt").exists(),
        "a file was written outside the working folder"
    );
}

#[tokio::test]
async fn shell_shows_the_end_of_a_line_longer_than_the_byte_limit() {
    let dir = tempfile::tempdir().unwrap();

    let (out, _) = call(
        dir.path(),
        "shell",
        json!({ "command": "head -c 200000 /dev/zero | tr '\\0' a; printf b" }),
    )
    .await;

    let stdout = out.split("--- stdout ---\n").nth(1).unwrap();
    assert_eq!(
        stdout,
        format!(
            "[output truncated: 1 lines, 200001 bytes; showing the last 1 lines]\n{}b",
            "a".repeat(49_999)
        )
    );
}

#[tokio::test]
async fn shell_returns_when_the_command_exits_even_if_a_background_job_holds_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();

    let (out, err) = call(
        dir.path(),
        "shell",
        json!({ "command": "sleep 3.75 & echo $!", "timeout_secs": 10 }),
    )
    .await;

    let took = started.elapsed();
    let job = out
        .strip_prefix("exit code: 0\n--- stdout ---\n")
        .and_then(|pid| pid.parse::<u32>().ok());
    if let Some(job) = job {
        let _ = std::process::Command::new("kill")
            .arg(job.to_string())
            .status();
    }
    assert!(!err, "{out}");
    assert!(job.is_some(), "expected the background job's pid: {out}");
    assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
}

#[tokio::test]
async fn shell_keeps_what_a_command_printed_before_its_timeout() {
    let dir = tempfile::tempdir().unwrap();

    let (out, err) = call(
        dir.path(),
        "shell",
        json!({ "command": "echo progress; sleep 36.5", "timeout_secs": 1 }),
    )
    .await;

    assert!(err, "{out}");
    assert_eq!(
        out,
        "command timed out after 1 s and was killed\n--- stdout ---\nprogress"
    );
}

#[tokio::test]
async fn read_file_takes_a_huge_limit_without_failing() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "one\ntwo\n");

    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "a.txt", "offset": 2, "limit": u64::MAX }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(out, "     2\ttwo\n[lines 2-2 of 2]");
}

#[tokio::test]
async fn edit_file_matches_multi_line_text_in_a_crlf_file_and_keeps_crlf() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "win.txt", "alpha\r\nbeta\r\ngamma\r\n");

    let (out, err) = call(dir.path(), "edit_file", json!({ "path": "win.txt", "old_string": "alpha\nbeta", "new_string": "alpha\nBETA\nbeta2" })).await;

    assert!(!err, "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("win.txt")).unwrap(),
        "alpha\r\nBETA\r\nbeta2\r\ngamma\r\n"
    );
}

#[tokio::test]
async fn cancelling_a_turn_kills_the_command_it_was_running() {
    let dir = tempfile::tempdir().unwrap();
    let marker = "sleep 38.75";
    let alive = || {
        std::process::Command::new("pgrep")
            .args(["-f", marker])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!alive(), "a `{marker}` process is already running");
    let transport = FakeTransport::new().respond(
        200,
        vec![&tool_reply(
            &[(
                "toolu_1",
                "shell",
                json!({ "command": format!("{marker} | cat"), "timeout_secs": 60 }),
            )],
            "tool_use",
        )],
    );
    let context = ToolContext::new(dir.path()).unwrap();
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context,
    );
    let mut history = vec![user("go")];

    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(800),
        agent.run_turn(&mut history, &mut (), &mut AllowAll),
    )
    .await;

    assert!(
        cancelled.is_err(),
        "the turn should still have been running"
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!alive(), "`{marker}` outlived the cancelled turn");
}

#[tokio::test]
async fn search_stops_at_the_result_cap_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "many.txt", &"hit\n".repeat(700));

    let (out, err) = call(dir.path(), "search", json!({ "pattern": "hit" })).await;

    assert!(!err, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 501);
    assert_eq!(lines[499], "many.txt:500:hit");
    assert_eq!(lines[500], "[stopped at 500 results]");
}

#[tokio::test]
async fn edit_file_with_an_empty_old_string_fills_an_existing_empty_file() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "empty.py", "");

    let (out, err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "empty.py", "old_string": "", "new_string": "print(1)\n" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("empty.py")).unwrap(),
        "print(1)\n"
    );
}

#[tokio::test]
async fn write_file_creates_a_file_and_the_folders_above_it() {
    let dir = tempfile::tempdir().unwrap();

    let (out, err) = call(
        dir.path(),
        "write_file",
        json!({ "path": "new/deep/c.txt", "content": "one\ntwo\n" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(out, "Created new/deep/c.txt (2 lines)");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new/deep/c.txt")).unwrap(),
        "one\ntwo\n"
    );
}

#[tokio::test]
async fn write_file_overwrites_a_file_whole() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "old first\nold second\nold third\n");

    let (out, err) = call(
        dir.path(),
        "write_file",
        json!({ "path": "a.txt", "content": "new\n" }),
    )
    .await;

    assert!(!err, "{out}");
    assert_eq!(out, "Overwrote a.txt (1 lines)");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "new\n"
    );
}

#[tokio::test]
async fn write_file_refuses_to_overwrite_a_file_that_is_not_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = b"caf\xe9\n".to_vec();
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("hi\n".encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(dir.path().join("legacy.txt"), &legacy).unwrap();
    std::fs::write(dir.path().join("utf16.txt"), &utf16).unwrap();

    for (path, before) in [("legacy.txt", &legacy), ("utf16.txt", &utf16)] {
        let (out, err) = call(
            dir.path(),
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;

        assert!(err, "{path}: {out}");
        assert_eq!(
            out,
            format!(
                "{path}: not UTF-8 text, so nothing was written. write_file writes UTF-8 and \
                 does not convert a file's encoding: change the file with `shell` in its own \
                 encoding, or delete it first to replace it with UTF-8 text"
            )
        );
        assert_eq!(&std::fs::read(dir.path().join(path)).unwrap(), before);
    }
}

#[tokio::test]
async fn a_file_whose_content_changed_without_a_later_time_is_changed_after_a_whole_read() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "edit.txt", "one\ntwo\n");
    write(dir.path(), "write.txt", "one\ntwo\n");
    let context = ToolContext::new(dir.path()).unwrap();
    for path in ["edit.txt", "write.txt"] {
        let (out, err) = call_in(&context, "read_file", json!({ "path": path })).await;
        assert!(!err, "{out}");
    }
    for path in ["edit.txt", "write.txt"] {
        write(dir.path(), path, "one\ntwo\nthree\n");
        age(dir.path(), path);
    }

    let (edit, edit_err) = call_in(
        &context,
        "edit_file",
        json!({ "path": "edit.txt", "old_string": "three", "new_string": "3" }),
    )
    .await;
    let (written, write_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "write.txt", "content": "new\n" }),
    )
    .await;

    assert!(!edit_err, "{edit}");
    assert!(
        edit.ends_with("Read it before edits that depend on surrounding content.)"),
        "{edit}"
    );
    assert!(write_err, "{written}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("write.txt")).unwrap(),
        "one\ntwo\nthree\n"
    );
}

#[tokio::test]
async fn a_compaction_forgets_only_the_reads_read_file_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    let long: String = (1..=2001).map(|i| format!("{i}\n")).collect();
    let wide: String = (0..100).map(|_| format!("{}\n", "w".repeat(600))).collect();
    let files = [
        ("long.txt", long.as_str(), json!({ "path": "long.txt" })),
        (
            "wide.txt",
            wide.as_str(),
            json!({ "path": "wide.txt", "limit": 200 }),
        ),
        (
            "asked.txt",
            long.as_str(),
            json!({ "path": "asked.txt", "limit": 5 }),
        ),
        (
            "part.txt",
            "one\ntwo\n",
            json!({ "path": "part.txt", "offset": 2 }),
        ),
    ];
    let context = ToolContext::new(dir.path()).unwrap();
    for (path, content, input) in &files {
        write(dir.path(), path, content);
        age(dir.path(), path);
        let (out, err) = call_in(&context, "read_file", input.clone()).await;
        assert!(!err, "{out}");
    }
    for (path, _, _) in &files {
        write(dir.path(), path, "changed\n");
    }

    context.forget_cut();

    let mut refused = Vec::new();
    for (path, _, _) in &files {
        let (_, err) = call_in(
            &context,
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;
        if err {
            refused.push(*path);
        }
    }
    assert_eq!(refused, ["asked.txt", "part.txt"]);
}

#[tokio::test]
async fn write_file_refuses_a_file_changed_since_it_was_read_whole_or_in_part() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "whole.txt", "one\ntwo\n");
    write(dir.path(), "part.txt", "one\ntwo\n");
    write(dir.path(), "kept.txt", "one\ntwo\n");
    write(dir.path(), "unread.txt", "one\n");
    let context = ToolContext::new(dir.path()).unwrap();
    for (path, input) in [
        ("whole.txt", json!({ "path": "whole.txt" })),
        (
            "part.txt",
            json!({ "path": "part.txt", "offset": 2, "limit": 1 }),
        ),
        ("kept.txt", json!({ "path": "kept.txt", "limit": 1 })),
    ] {
        age(dir.path(), path);
        let (out, err) = call_in(&context, "read_file", input).await;
        assert!(!err, "{out}");
    }
    write(dir.path(), "whole.txt", "changed\n");
    write(dir.path(), "part.txt", "changed\n");
    age(dir.path(), "unread.txt");
    write(dir.path(), "unread.txt", "changed\n");

    for path in ["whole.txt", "part.txt"] {
        let (out, err) = call_in(
            &context,
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;

        assert!(err, "{path}: {out}");
        assert_eq!(
            out,
            format!(
                "{path}: modified since it was read, either by the user or by a linter. Read it \
                 again before attempting to write it."
            )
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            "changed\n"
        );
    }
    for path in ["kept.txt", "unread.txt"] {
        let (out, err) = call_in(
            &context,
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;

        assert!(!err, "{path}: {out}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            "new\n"
        );
    }
}

#[tokio::test]
async fn write_file_refuses_a_notebook_not_read_first() {
    let dir = tempfile::tempdir().unwrap();
    let cells = json!({ "cells": [], "metadata": {}, "nbformat": 4, "nbformat_minor": 5 });
    notebook(dir.path(), "a.ipynb", &cells);
    notebook(dir.path(), "b.IPYNB", &cells);
    let context = ToolContext::new(dir.path()).unwrap();
    let content = cells.to_string();

    let (unread, unread_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "a.ipynb", "content": content }),
    )
    .await;
    let (upper, upper_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "b.IPYNB", "content": content }),
    )
    .await;
    let (out, err) = call_in(&context, "read_file", json!({ "path": "a.ipynb" })).await;
    assert!(!err, "{out}");
    let (read, read_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "a.ipynb", "content": content }),
    )
    .await;
    let (new, new_err) = call_in(
        &context,
        "write_file",
        json!({ "path": "c.ipynb", "content": content }),
    )
    .await;

    assert!(unread_err, "{unread}");
    assert_eq!(
        unread,
        "a.ipynb: a notebook that has not been read yet. Read it first before writing to it."
    );
    assert!(upper_err, "{upper}");
    assert!(!read_err, "{read}");
    assert!(!new_err, "{new}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.ipynb")).unwrap(),
        content
    );
}

#[tokio::test]
async fn write_file_refuses_a_folder_or_a_pipe_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("folder")).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(dir.path().join("pipe.txt"))
        .status()
        .unwrap();
    assert!(status.success());

    for path in ["folder", "pipe.txt"] {
        let (out, err) = call(
            dir.path(),
            "write_file",
            json!({ "path": path, "content": "new\n" }),
        )
        .await;

        assert!(err, "{path}: {out}");
        assert_eq!(
            out,
            format!("{path}: not a regular file, so nothing was written")
        );
    }
    assert!(dir.path().join("folder").is_dir());
}

#[tokio::test]
async fn write_file_stays_in_the_working_folder_and_away_from_env_files() {
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), "other.txt", "keep");
    write(outer.path(), "work/.env", "KEY=secret\n");
    write(outer.path(), "work/.env.example", "KEY=\n");
    let root = outer.path().join("work");
    std::os::unix::fs::symlink(outer.path().join("made.txt"), root.join("dangling.txt")).unwrap();
    std::os::unix::fs::symlink(root.join(".env"), root.join("settings.txt")).unwrap();

    for path in ["../other.txt", "../made.txt"] {
        let (out, err) = call(&root, "write_file", json!({ "path": path, "content": "x" })).await;
        assert!(
            err && out.contains("outside the working folder"),
            "{path}: {out}"
        );
    }
    let (dangling, dangling_err) = call(
        &root,
        "write_file",
        json!({ "path": "dangling.txt", "content": "x" }),
    )
    .await;
    assert!(dangling_err, "{dangling}");
    for path in [".env", "app/.env.local", "settings.txt"] {
        let (out, err) = call(&root, "write_file", json!({ "path": path, "content": "x" })).await;
        assert!(err && out.contains("may hold secrets"), "{path}: {out}");
    }
    let (example, example_err) = call(
        &root,
        "write_file",
        json!({ "path": ".env.example", "content": "KEY=example\n" }),
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(outer.path().join("other.txt")).unwrap(),
        "keep"
    );
    assert!(!outer.path().join("made.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join(".env")).unwrap(),
        "KEY=secret\n"
    );
    assert!(!root.join("app").exists());
    assert!(!example_err, "{example}");
    assert_eq!(
        std::fs::read_to_string(root.join(".env.example")).unwrap(),
        "KEY=example\n"
    );
}

#[tokio::test]
async fn write_file_writes_a_replacement_character_like_any_other() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "old.txt", "plain\n");

    for path in ["old.txt", "fresh.txt"] {
        let (out, err) = call(
            dir.path(),
            "write_file",
            json!({ "path": path, "content": "bad \u{fffd} here\n" }),
        )
        .await;

        assert!(!err, "{path}: {out}");
        assert_eq!(
            std::fs::read(dir.path().join(path)).unwrap(),
            b"bad \xef\xbf\xbd here\n"
        );
    }
}

#[tokio::test]
async fn read_and_edit_refuse_env_files_but_not_the_example() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".env", "ANTHROPIC_API_KEY=sk-ant-secret\n");
    write(dir.path(), "app/.env.local", "TOKEN=t\n");
    write(dir.path(), ".env.example", "ANTHROPIC_API_KEY=\n");
    std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("settings.txt")).unwrap();

    for path in [".env", "app/.env.local", "settings.txt"] {
        let (out, err) = call(dir.path(), "read_file", json!({ "path": path })).await;
        assert!(err && out.contains("may hold secrets"), "{path}: {out}");
        assert!(!out.contains("sk-ant-secret"), "{path}: {out}");
    }
    let (edit, edit_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": ".env", "old_string": "sk-ant-secret", "new_string": "x" }),
    )
    .await;
    let (example, example_err) =
        call(dir.path(), "read_file", json!({ "path": ".env.example" })).await;

    assert!(edit_err && edit.contains("may hold secrets"), "{edit}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".env")).unwrap(),
        "ANTHROPIC_API_KEY=sk-ant-secret\n"
    );
    assert!(!example_err, "{example}");
    assert_eq!(example, "     1\tANTHROPIC_API_KEY=");
}

#[tokio::test]
async fn file_tools_refuse_env_files_whatever_the_case_of_the_name() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".ENV", "ANTHROPIC_API_KEY=sk-ant-secret\n");
    write(dir.path(), "app/.Env.Local", "TOKEN=t\n");
    write(dir.path(), "docs/.ENV.Example", "ANTHROPIC_API_KEY=\n");

    for path in [".ENV", "app/.Env.Local"] {
        let (out, err) = call(dir.path(), "read_file", json!({ "path": path })).await;
        assert!(err && out.contains("may hold secrets"), "{path}: {out}");
        assert!(!out.contains("sk-ant-secret"), "{path}: {out}");
    }
    let (edit, edit_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": ".ENV", "old_string": "sk-ant-secret", "new_string": "x" }),
    )
    .await;
    let (written, write_err) = call(
        dir.path(),
        "write_file",
        json!({ "path": "app/.eNv", "content": "KEY=new\n" }),
    )
    .await;
    let (example, example_err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "docs/.ENV.Example" }),
    )
    .await;

    assert!(edit_err && edit.contains("may hold secrets"), "{edit}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".ENV")).unwrap(),
        "ANTHROPIC_API_KEY=sk-ant-secret\n"
    );
    assert!(
        write_err && written.contains("may hold secrets"),
        "{written}"
    );
    assert!(!dir.path().join("app/.eNv").exists());
    assert!(!example_err, "{example}");
    assert_eq!(example, "     1\tANTHROPIC_API_KEY=");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn file_tools_refuse_an_env_file_whose_name_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join(std::ffi::OsStr::from_bytes(b".env.\xff"));
    let other = dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"notes\xff.txt"));
    std::fs::write(&secret, "KEY=sk-nonutf8\n").unwrap();
    std::fs::write(&other, "plain\n").unwrap();
    std::os::unix::fs::symlink(&secret, dir.path().join("settings.txt")).unwrap();
    std::os::unix::fs::symlink(&other, dir.path().join("notes.txt")).unwrap();

    let (read, read_err) = call(dir.path(), "read_file", json!({ "path": "settings.txt" })).await;
    let (edit, edit_err) = call(
        dir.path(),
        "edit_file",
        json!({ "path": "settings.txt", "old_string": "sk-nonutf8", "new_string": "x" }),
    )
    .await;
    let (notes, notes_err) = call(dir.path(), "read_file", json!({ "path": "notes.txt" })).await;

    assert!(read_err && read.contains("may hold secrets"), "{read}");
    assert!(!read.contains("sk-nonutf8"), "{read}");
    assert!(edit_err && edit.contains("may hold secrets"), "{edit}");
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "KEY=sk-nonutf8\n"
    );
    assert!(!notes_err, "{notes}");
    assert_eq!(notes, "     1\tplain");
}

#[tokio::test]
async fn search_refuses_an_env_file_given_as_its_path() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".env", "ANTHROPIC_API_KEY=sk-ant-secret\n");
    write(
        dir.path(),
        "app/.ENV.local",
        "ANTHROPIC_API_KEY=sk-ant-local\n",
    );
    write(dir.path(), ".env.example", "ANTHROPIC_API_KEY=\n");
    std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("settings.txt")).unwrap();

    for path in [".env", "./.env", "app/.ENV.local", "settings.txt"] {
        let (out, err) = call(
            dir.path(),
            "search",
            json!({ "pattern": "KEY", "path": path }),
        )
        .await;
        assert!(err && out.contains("may hold secrets"), "{path}: {out}");
        assert!(!out.contains("sk-ant"), "{path}: {out}");
    }
    let (example, example_err) = call(
        dir.path(),
        "search",
        json!({ "pattern": "KEY", "path": ".env.example" }),
    )
    .await;
    let (app, app_err) = call(
        dir.path(),
        "search",
        json!({ "pattern": "KEY", "path": "app" }),
    )
    .await;

    assert!(!example_err, "{example}");
    assert_eq!(example, ".env.example:1:ANTHROPIC_API_KEY=");
    assert!(!app_err, "{app}");
    assert_eq!(
        app,
        "no matches (hidden files and paths in .gitignore are not searched)"
    );
}

#[tokio::test]
async fn a_folder_search_leaves_out_env_files_that_an_ignore_file_lets_in() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".gitignore", "!.env*\n");
    write(dir.path(), "sub/.ignore", "!.ENV\n");
    write(dir.path(), ".env", "ANTHROPIC_API_KEY=sk-ant-secret\n");
    write(dir.path(), "sub/.env.local", "LOCAL_API_KEY=sk-local\n");
    write(dir.path(), "sub/.ENV", "UPPER_API_KEY=sk-upper\n");
    write(dir.path(), "src/a.rs", "const API_KEY: &str = \"\";\n");

    let (lines, lines_err) = call(dir.path(), "search", json!({ "pattern": "API_KEY" })).await;
    let (names, names_err) = call(dir.path(), "search", json!({ "glob": "*" })).await;

    assert!(!lines_err, "{lines}");
    assert_eq!(lines, "src/a.rs:1:const API_KEY: &str = \"\";");
    assert!(!names_err, "{names}");
    assert_eq!(names, "src/a.rs");
}

/// Denies every call and records which tools it was asked about.
struct DenyAll(Vec<String>);

impl just_harness::agent::Approver for DenyAll {
    async fn approve(
        &mut self,
        request: &just_harness::agent::ApprovalRequest<'_>,
    ) -> just_harness::agent::Approval {
        self.0.push(request.name.to_string());
        just_harness::agent::Approval::Deny(None)
    }

    async fn start_servers(
        &mut self,
        _question: &just_harness::lsp::StartQuestion,
    ) -> Option<bool> {
        None
    }
}

#[tokio::test]
async fn shell_edit_file_and_write_file_ask_first_while_read_file_and_search_do_not() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "keep\n");
    let calls = [
        ("toolu_1", "read_file", json!({ "path": "a.txt" })),
        ("toolu_2", "search", json!({ "pattern": "keep" })),
        (
            "toolu_3",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "keep", "new_string": "gone" }),
        ),
        ("toolu_4", "shell", json!({ "command": "touch ran.txt" })),
        (
            "toolu_5",
            "write_file",
            json!({ "path": "a.txt", "content": "gone\n" }),
        ),
        (
            "toolu_6",
            "write_file",
            json!({ "path": "b.txt", "content": "new\n" }),
        ),
    ];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let context = ToolContext::new(dir.path()).unwrap();
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context,
    );
    let mut approver = DenyAll(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();

    assert_eq!(
        approver.0,
        vec!["edit_file", "shell", "write_file", "write_file"]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "keep\n"
    );
    assert!(!dir.path().join("ran.txt").exists());
    assert!(!dir.path().join("b.txt").exists());
    let results = &sent_body(&transport, 1)["messages"][2]["content"];
    assert_eq!(results[0]["content"], "     1\tkeep");
    assert_eq!(results[1]["content"], "a.txt:1:keep");
}

/// Allows every call and records what each approval request showed.
struct Recorder(Vec<(String, String, String)>);

impl just_harness::agent::Approver for Recorder {
    async fn approve(
        &mut self,
        request: &just_harness::agent::ApprovalRequest<'_>,
    ) -> just_harness::agent::Approval {
        self.0.push((
            request.name.to_string(),
            request.preview.clone(),
            request.key.clone(),
        ));
        just_harness::agent::Approval::Allow
    }

    async fn start_servers(
        &mut self,
        _question: &just_harness::lsp::StartQuestion,
    ) -> Option<bool> {
        None
    }
}

#[tokio::test]
async fn approval_requests_show_the_command_or_the_edit_and_its_real_target() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "real.txt", "keep\n");
    std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("notes.txt")).unwrap();
    let calls = [
        (
            "toolu_1",
            "shell",
            json!({ "command": "echo hi", "timeout_secs": 5 }),
        ),
        (
            "toolu_2",
            "edit_file",
            json!({ "path": "notes.txt", "old_string": "keep", "new_string": "gone\nmore" }),
        ),
    ];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let context = ToolContext::new(dir.path()).unwrap();
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context,
    );
    let mut approver = Recorder(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();

    assert_eq!(
        approver.0[0],
        (
            "shell".into(),
            "$ echo hi\n(timeout 5 s)".into(),
            "echo hi".into()
        )
    );
    assert_eq!(
        approver.0[1],
        (
            "edit_file".into(),
            "notes.txt -> real.txt\n- keep\n+ gone\n+ more".into(),
            "notes.txt".into()
        )
    );
}

#[tokio::test]
async fn edit_file_approval_says_when_it_replaces_every_occurrence() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "x\nx\n");
    let calls = [
        (
            "toolu_1",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "x", "new_string": "y", "replace_all": true }),
        ),
        (
            "toolu_2",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "y", "new_string": "z", "replace_all": false }),
        ),
    ];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        ToolContext::new(dir.path()).unwrap(),
    );
    let mut approver = Recorder(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();

    assert_eq!(approver.0[0].1, "a.txt\n(every occurrence)\n- x\n+ y");
    assert_eq!(approver.0[1].1, "a.txt\n- y\n+ z");
}

#[tokio::test]
async fn edit_file_approval_with_an_empty_old_string_says_what_it_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "blank.txt", " \n");
    let calls = [
        (
            "toolu_1",
            "edit_file",
            json!({ "path": "blank.txt", "old_string": "", "new_string": "x" }),
        ),
        (
            "toolu_2",
            "edit_file",
            json!({ "path": "new.txt", "old_string": "", "new_string": "y" }),
        ),
    ];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        ToolContext::new(dir.path()).unwrap(),
    );
    let mut approver = Recorder(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();

    assert_eq!(
        approver.0[0].1,
        "blank.txt\n(overwrites the file's 2 bytes)\n+ x"
    );
    assert_eq!(approver.0[1].1, "new.txt\n(new file)\n+ y");
}

#[tokio::test]
async fn write_file_approval_says_what_it_overwrites_and_shows_the_new_content() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "real.txt", "old content\n");
    std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("notes.txt")).unwrap();
    let calls = [
        (
            "toolu_1",
            "write_file",
            json!({ "path": "notes.txt", "content": "first\nsecond\n" }),
        ),
        (
            "toolu_2",
            "write_file",
            json!({ "path": "new/c.txt", "content": "hello\n" }),
        ),
    ];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let context = ToolContext::new(dir.path()).unwrap();
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context,
    );
    let mut approver = Recorder(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();

    assert_eq!(
        approver.0,
        vec![
            (
                "write_file".into(),
                "notes.txt -> real.txt\n(overwrites the file's 12 bytes)\n+ first\n+ second".into(),
                "notes.txt".into()
            ),
            (
                "write_file".into(),
                "new/c.txt\n(new file)\n+ hello".into(),
                "new/c.txt".into()
            ),
        ]
    );
}

#[tokio::test]
async fn write_file_approval_calls_a_file_new_only_when_it_is_not_there() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "locked/f.txt", "abc");
    let locked = dir.path().join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    let calls = [(
        "toolu_1",
        "write_file",
        json!({ "path": "locked/f.txt", "content": "new\n" }),
    )];
    let transport = FakeTransport::new()
        .respond(200, vec![&tool_reply(&calls, "tool_use")])
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let context = ToolContext::new(dir.path()).unwrap();
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        context,
    );
    let mut approver = Recorder(Vec::new());

    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut approver)
        .await
        .unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(approver.0[0].1, "locked/f.txt\n+ new");
    assert_eq!(
        std::fs::read_to_string(locked.join("f.txt")).unwrap(),
        "abc"
    );
}

#[test]
fn a_folder_allowed_besides_the_working_folder_is_reachable_by_its_absolute_path() {
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), "work/a.txt", "a");
    write(outer.path(), "memory/MEMORY.md", "- note");
    write(outer.path(), "memory/.env", "KEY=1");
    write(outer.path(), "other/b.txt", "b");
    let memory = outer.path().join("memory");
    let context = ToolContext::new(outer.path().join("work"))
        .unwrap()
        .allow(&memory)
        .unwrap();
    let canonical = memory.canonicalize().unwrap();

    let index = canonical.join("MEMORY.md");
    assert_eq!(
        context.resolve_file(index.to_str().unwrap()),
        Ok(index.clone())
    );
    let new = canonical.join("role.md");
    assert_eq!(context.resolve_file(new.to_str().unwrap()), Ok(new));
    assert!(
        context
            .resolve_file(canonical.join(".env").to_str().unwrap())
            .is_err()
    );
    let other = outer.path().join("other/b.txt");
    assert!(
        context
            .resolve_file(other.to_str().unwrap())
            .unwrap_err()
            .contains("outside")
    );
    assert!(context.resolve_file("../memory/../other/b.txt").is_err());
    assert_eq!(context.allowed(), [canonical]);
}

/// The bytes of an opaque PNG; `noisy` ones do not compress.
fn png(width: u32, height: u32, noisy: bool) -> Vec<u8> {
    let mut seed = 1u32;
    let image = image::RgbImage::from_fn(width, height, |_, _| {
        if noisy {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        } else {
            image::Rgb([128, 128, 128])
        }
    });
    encode(&image::DynamicImage::ImageRgb8(image))
}

fn encode(image: &image::DynamicImage) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// Runs `read_file` on `path` in `root` and returns the user message that
/// carries the result.
async fn read_message(root: &Path, input: Value) -> Value {
    let transport = FakeTransport::new()
        .respond(
            200,
            vec![&tool_reply(&[("toolu_1", "read_file", input)], "tool_use")],
        )
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        ToolContext::new(root).unwrap(),
    );
    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut AllowAll)
        .await
        .unwrap();
    sent_body(&transport, 1)["messages"][2]["content"].clone()
}

fn decoded(source: &Value) -> Vec<u8> {
    BASE64
        .decode(source["data"].as_str().unwrap())
        .expect("base64 data")
}

#[tokio::test]
async fn read_file_returns_an_image_within_the_limits_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = png(4, 4, false);
    std::fs::write(dir.path().join("small.png"), &bytes).unwrap();

    let message = read_message(dir.path(), json!({ "path": "small.png" })).await;

    assert_eq!(
        message,
        json!([{
            "type": "tool_result",
            "tool_use_id": "toolu_1",
            "content": [{
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": BASE64.encode(&bytes),
                },
            }],
        }])
    );
}

#[tokio::test]
async fn read_file_tells_an_image_by_its_bytes_not_its_extension() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["named.jpg", "no_extension", "UPPER.PNG"] {
        std::fs::write(dir.path().join(name), png(4, 4, false)).unwrap();
        let message = read_message(dir.path(), json!({ "path": name })).await;
        let block = &message[0]["content"][0];
        assert_eq!(block["type"], "image", "{name}");
        assert_eq!(block["source"]["media_type"], "image/png", "{name}");
    }
}

#[tokio::test]
async fn read_file_shrinks_a_long_edge_to_2000_and_says_so_after_the_results() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("wide.png"), png(4000, 3000, false)).unwrap();
    std::fs::write(dir.path().join("edge.png"), png(2000, 100, false)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "wide.png" })).await;

    let source = &message[0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/png");
    let sent = image::load_from_memory(&decoded(source)).unwrap();
    assert_eq!((sent.width(), sent.height()), (2000, 1500));
    assert_eq!(
        message[1],
        json!({
            "type": "text",
            "text": "[Image: original 4000x3000, displayed at 2000x1500. Multiply coordinates by 2.00 to map to original image.]",
        })
    );
    assert_eq!(message.as_array().unwrap().len(), 2);

    let message = read_message(dir.path(), json!({ "path": "edge.png" })).await;
    assert_eq!(
        message.as_array().unwrap().len(),
        1,
        "2000 is within the limit"
    );
    let sent = image::load_from_memory(&decoded(&message[0]["content"][0]["source"])).unwrap();
    assert_eq!((sent.width(), sent.height()), (2000, 100));
}

#[tokio::test]
async fn read_file_rounds_the_scaled_edge_to_the_nearest_pixel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("just.png"), png(2001, 100, false)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "just.png" })).await;

    let sent = image::load_from_memory(&decoded(&message[0]["content"][0]["source"])).unwrap();
    assert_eq!((sent.width(), sent.height()), (2000, 100));
    assert_eq!(
        message[1]["text"],
        "[Image: original 2001x100, displayed at 2000x100. Multiply coordinates by 1.00 to map to original image.]"
    );
}

#[tokio::test]
async fn read_file_keeps_a_small_edge_at_one_pixel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("line.png"), png(9000, 1, false)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "line.png" })).await;

    let sent = image::load_from_memory(&decoded(&message[0]["content"][0]["source"])).unwrap();
    assert_eq!((sent.width(), sent.height()), (2000, 1));
}

#[tokio::test]
async fn read_file_sends_an_image_over_a_megabyte_as_jpeg_of_the_same_size() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = png(800, 800, true);
    assert!(bytes.len() > 1_000_000, "{}", bytes.len());
    std::fs::write(dir.path().join("noise.png"), &bytes).unwrap();

    let message = read_message(dir.path(), json!({ "path": "noise.png" })).await;

    let source = &message[0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let sent = decoded(source);
    assert!(sent.len() <= 1_000_000, "{}", sent.len());
    let sent = image::load_from_memory_with_format(&sent, image::ImageFormat::Jpeg).unwrap();
    assert_eq!((sent.width(), sent.height()), (800, 800));
    assert_eq!(message.as_array().unwrap().len(), 1, "nothing was resized");
}

#[tokio::test]
async fn read_file_keeps_an_image_of_at_most_a_megabyte_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = png(300, 300, true);
    assert!(bytes.len() < 1_000_000);
    std::fs::write(dir.path().join("noise.png"), &bytes).unwrap();

    let message = read_message(dir.path(), json!({ "path": "noise.png" })).await;

    assert_eq!(decoded(&message[0]["content"][0]["source"]), bytes);
}

#[tokio::test]
async fn read_file_puts_transparency_on_white_when_it_makes_a_jpeg() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = 1u32;
    let image = image::RgbaImage::from_fn(800, 800, |x, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_le_bytes();
        if x < 400 {
            image::Rgba([0, 0, 0, 0])
        } else {
            image::Rgba([r, g, b, 255])
        }
    });
    let bytes = encode(&image::DynamicImage::ImageRgba8(image));
    assert!(bytes.len() > 1_000_000, "{}", bytes.len());
    std::fs::write(dir.path().join("clear.png"), bytes).unwrap();

    let message = read_message(dir.path(), json!({ "path": "clear.png" })).await;

    let source = &message[0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let sent = image::load_from_memory(&decoded(source)).unwrap().to_rgb8();
    let pixel = sent.get_pixel(100, 400).0;
    assert!(pixel.iter().all(|&c| c > 240), "{pixel:?}");
}

#[tokio::test]
async fn read_file_puts_every_result_before_the_text_after_them() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("wide.png"), png(4000, 10, false)).unwrap();
    write(dir.path(), "a.txt", "alpha\n");
    let transport = FakeTransport::new()
        .respond(
            200,
            vec![&tool_reply(
                &[
                    ("t1", "read_file", json!({ "path": "wide.png" })),
                    ("t2", "read_file", json!({ "path": "a.txt" })),
                ],
                "tool_use",
            )],
        )
        .respond(200, vec![&text_reply("ok", "end_turn")]);
    let agent = Agent::new(
        Client::with_transport(config(), &transport),
        "claude-haiku-5-5",
        builtin(),
        ToolContext::new(dir.path()).unwrap(),
    );
    agent
        .run_turn(&mut vec![user("go")], &mut (), &mut AllowAll)
        .await
        .unwrap();

    let message = &sent_body(&transport, 1)["messages"][2]["content"];
    let kinds: Vec<&str> = message
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["tool_result", "tool_result", "text"]);
}

#[tokio::test]
async fn read_file_refuses_what_is_not_the_image_its_name_says() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "login.png", "<html>log in</html>\n");
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "login.png" })).await;
    assert!(err, "{out}");
    assert!(out.contains("not a valid PNG/JPEG/GIF/WebP"), "{out}");

    write(dir.path(), "empty.png", "");
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "empty.png" })).await;
    assert!(err, "{out}");
    assert!(out.contains("empty"), "{out}");

    let mut cut = png(4, 4, false);
    cut.truncate(30);
    std::fs::write(dir.path().join("cut.png"), cut).unwrap();
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "cut.png" })).await;
    assert!(err, "{out}");
    assert!(out.contains("could not be decoded"), "{out}");
}

#[tokio::test]
async fn read_file_refuses_an_image_file_over_128_megabytes_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(dir.path().join("huge.png")).unwrap();
    file.set_len(128 * 1024 * 1024 + 1).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "huge.png" })).await;

    assert!(err, "{out}");
    assert!(out.contains("too large to read as an image"), "{out}");

    file.set_len(128 * 1024 * 1024).unwrap();
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "huge.png" })).await;
    assert!(err, "{out}");
    assert!(
        !out.contains("too large"),
        "128 MB itself is allowed: {out}"
    );
}

#[tokio::test]
async fn read_file_refuses_a_binary_format_by_its_extension() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.zip", "b.bin", "c.HEIC", "d.dat", "e.xlsx", "f.parquet"] {
        // ASCII, so only the extension can be what refuses it.
        write(dir.path(), name, "plain\n");
        let (out, err) = call(dir.path(), "read_file", json!({ "path": name })).await;
        assert!(err, "{name}: {out}");
        assert!(out.contains("cannot read binary files"), "{name}: {out}");
    }
}

#[tokio::test]
async fn read_file_still_reads_text_under_an_unknown_extension_or_none() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "notes.unknownext", "hello\n");
    write(dir.path(), "README", "hi\n");
    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "notes.unknownext" }),
    )
    .await;
    assert_eq!((out.as_str(), err), ("     1\thello", false));
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "README" })).await;
    assert_eq!((out.as_str(), err), ("     1\thi", false));
}

#[tokio::test]
async fn read_file_keeps_a_text_extension_as_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pic.txt"), png(4, 4, false)).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "pic.txt" })).await;

    assert!(err, "{out}");
    assert!(out.contains("not UTF-8 text"), "{out}");
}

fn notebook(root: &Path, name: &str, notebook: &Value) {
    std::fs::write(root.join(name), notebook.to_string()).unwrap();
}

#[tokio::test]
async fn read_file_returns_a_notebooks_cells_with_their_outputs_and_images() {
    let dir = tempfile::tempdir().unwrap();
    let picture = BASE64.encode(png(4, 4, false));
    notebook(
        dir.path(),
        "n.ipynb",
        &json!({
            "cells": [
                { "cell_type": "markdown", "id": "md1", "metadata": {}, "source": ["# Title\n", "text"] },
                { "cell_type": "code", "id": "c1", "metadata": {}, "source": ["print(1)"],
                  "outputs": [{ "output_type": "stream", "name": "stdout", "text": ["1\n"] }] },
                { "cell_type": "code", "id": "c2", "metadata": {}, "source": ["plot()"],
                  "outputs": [{ "output_type": "display_data", "metadata": {},
                                "data": { "image/png": picture, "text/plain": ["<Figure>"] } }] },
            ],
            "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
        }),
    );

    let message = read_message(dir.path(), json!({ "path": "n.ipynb" })).await;

    let content = &message[0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 2);
    assert_eq!(
        content[0],
        json!({
            "type": "text",
            "text": "<cell id=\"md1\"><cell_type>markdown</cell_type># Title\ntext</cell id=\"md1\">\n<cell id=\"c1\">print(1)</cell id=\"c1\">\n\n1\n\n<cell id=\"c2\">plot()</cell id=\"c2\">\n\n<Figure>",
        })
    );
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
}

#[tokio::test]
async fn read_file_handles_a_notebooks_other_languages_ids_and_output_kinds() {
    let dir = tempfile::tempdir().unwrap();
    // The data is a PNG whatever key it is under.
    let picture = BASE64.encode(png(4, 4, false));
    notebook(
        dir.path(),
        "edge.ipynb",
        &json!({
            "cells": [
                { "cell_type": "code", "metadata": {}, "source": "no_id()",
                  "outputs": [{ "output_type": "execute_result", "metadata": {},
                                "data": { "text/plain": ["42"] } }] },
                { "cell_type": "raw", "metadata": {}, "source": ["raw text"] },
                { "cell_type": "code", "id": "e1", "metadata": {}, "source": ["boom()"],
                  "outputs": [{ "output_type": "error", "ename": "ValueError", "evalue": "bad",
                                "traceback": ["tb line 1", "tb line 2"] }] },
                { "cell_type": "code", "id": "t1", "metadata": {}, "source": ["long()"],
                  "outputs": [{ "output_type": "stream", "name": "stdout", "text": "x".repeat(20_000) }] },
                { "cell_type": "code", "id": "j1", "metadata": {}, "source": ["both()"],
                  "outputs": [
                      { "output_type": "display_data", "metadata": {},
                        "data": { "image/jpeg": picture, "text/html": ["<b>h</b>"] } },
                      { "output_type": "stream", "name": "stderr", "text": ["warn\n"] },
                  ] },
            ],
            "metadata": { "language_info": { "name": "julia" } },
            "nbformat": 4, "nbformat_minor": 4,
        }),
    );

    let message = read_message(dir.path(), json!({ "path": "edge.ipynb" })).await;

    let content = &message[0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 3);
    assert_eq!(
        content[0]["text"],
        "<cell id=\"cell-0\"><language>julia</language>no_id()</cell id=\"cell-0\">\n\n42\n<cell id=\"cell-1\"><cell_type>raw</cell_type>raw text</cell id=\"cell-1\">\n<cell id=\"e1\"><language>julia</language>boom()</cell id=\"e1\">\n\nValueError: bad\ntb line 1\ntb line 2\n<cell id=\"t1\"><language>julia</language>long()</cell id=\"t1\">\n\nOutputs are too large to include. Use a shell command: cat <notebook_path> | jq '.cells[3].outputs'\n<cell id=\"j1\"><language>julia</language>both()</cell id=\"j1\">"
    );
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content[2]["text"], "\nwarn\n");
}

#[tokio::test]
async fn read_file_keeps_a_notebooks_outputs_of_at_most_10000_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cell = |n: usize| {
        json!({
            "cells": [{ "cell_type": "code", "id": "c", "metadata": {}, "source": [],
                        "outputs": [
                            { "output_type": "stream", "name": "stdout", "text": "x".repeat(n / 2) },
                            { "output_type": "stream", "name": "stderr", "text": "y".repeat(n - n / 2) },
                        ] }],
            "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
        })
    };
    notebook(dir.path(), "fits.ipynb", &cell(10_000));
    notebook(dir.path(), "over.ipynb", &cell(10_001));

    let fits = read_message(dir.path(), json!({ "path": "fits.ipynb" })).await;
    let over = read_message(dir.path(), json!({ "path": "over.ipynb" })).await;

    assert!(
        !fits[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("too large")
    );
    assert!(
        over[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("too large")
    );
}

#[tokio::test]
async fn read_file_keeps_the_text_of_an_output_whose_image_does_not_decode() {
    let dir = tempfile::tempdir().unwrap();
    notebook(
        dir.path(),
        "bad.ipynb",
        &json!({
            "cells": [{ "cell_type": "code", "id": "c", "metadata": {}, "source": [],
                        "outputs": [{ "output_type": "display_data", "metadata": {},
                                      "data": { "image/png": "bm90IGEgcGljdHVyZQ==", "text/plain": "kept" } }] }],
            "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
        }),
    );

    let message = read_message(dir.path(), json!({ "path": "bad.ipynb" })).await;

    let content = &message[0]["content"];
    assert_eq!(content.as_array().unwrap().len(), 1, "{content}");
    let text = content[0]["text"].as_str().unwrap();
    assert!(
        text.contains("kept") && text.contains("[an image output"),
        "{text}"
    );
}

#[tokio::test]
async fn read_file_decodes_notebook_images_split_over_lines() {
    let dir = tempfile::tempdir().unwrap();
    let picture = BASE64.encode(png(4, 4, false));
    let (head, tail) = picture.split_at(20);
    notebook(
        dir.path(),
        "split.ipynb",
        &json!({
            "cells": [{ "cell_type": "code", "id": "c", "metadata": {}, "source": [],
                        "outputs": [{ "output_type": "display_data", "metadata": {},
                                      "data": { "image/png": format!("{head}\n{tail}\n") } }] }],
            "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
        }),
    );

    let message = read_message(dir.path(), json!({ "path": "split.ipynb" })).await;

    assert_eq!(message[0]["content"][1]["type"], "image");
}

#[tokio::test]
async fn read_file_refuses_a_notebook_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "broken.ipynb", "{not json");
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "broken.ipynb" })).await;
    assert!(err, "{out}");
    assert!(out.contains("not valid JSON"), "{out}");

    write(dir.path(), "nocells.ipynb", "{\"metadata\":{}}");
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "nocells.ipynb" })).await;
    assert!(err, "{out}");
    assert!(out.contains("not a valid Jupyter notebook"), "{out}");

    write(
        dir.path(),
        "nosource.ipynb",
        "{\"cells\":[{\"cell_type\":\"code\",\"source\":1}]}",
    );
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "nosource.ipynb" })).await;
    assert!(err, "{out}");
    assert!(out.contains("not a valid Jupyter notebook"), "{out}");
}

#[tokio::test]
async fn read_file_refuses_a_notebook_over_its_size_limits() {
    let dir = tempfile::tempdir().unwrap();
    let cells = |n: usize| {
        json!({
            "cells": [{ "cell_type": "markdown", "id": "b", "metadata": {}, "source": ["y".repeat(n)] }],
            "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
        })
    };
    let wrapper = "<cell id=\"b\"><cell_type>markdown</cell_type></cell id=\"b\">".len();
    notebook(dir.path(), "fits.ipynb", &cells(100_000 - wrapper));
    notebook(dir.path(), "tokens.ipynb", &cells(100_000 - wrapper + 1));
    notebook(dir.path(), "over.ipynb", &cells(256 * 1024 - wrapper + 1));

    let message = read_message(dir.path(), json!({ "path": "fits.ipynb" })).await;
    assert_eq!(message[0].get("is_error"), None);

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "tokens.ipynb" })).await;
    assert!(err, "{out}");
    assert!(out.contains("25000 tokens"), "{out}");

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "over.ipynb" })).await;
    assert!(err, "{out}");
    assert!(
        out.contains("exceeds maximum allowed size (256KB)"),
        "{out}"
    );

    let file = std::fs::File::create(dir.path().join("huge.ipynb")).unwrap();
    file.set_len(100 * 1024 * 1024 + 1).unwrap();
    let (out, err) = call(dir.path(), "read_file", json!({ "path": "huge.ipynb" })).await;
    assert!(err, "{out}");
    assert!(out.contains("too large"), "{out}");
}

/// A PDF of `pages` empty pages of 200x200 points.
fn pdf(pages: usize) -> Vec<u8> {
    titled_pdf(pages, None)
}

/// [`pdf`], with `title` in its document information.
fn titled_pdf(pages: usize, title: Option<&str>) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + i)).collect();
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        format!("<</Type/Pages/Kids[{}]/Count {pages}>>", kids.join(" ")),
    ];
    for _ in 0..pages {
        objects.push("<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]>>".to_string());
    }
    let info = title.map(|title| {
        objects.push(format!("<</Title({title})>>"));
        format!("/Info {} 0 R", objects.len())
    });
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj{object}endobj\n", i + 1);
    }
    let table = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for offset in offsets {
        out += &format!("{offset:010} 00000 n \n");
    }
    out += &format!(
        "trailer<</Size {}/Root 1 0 R{}>>\nstartxref\n{table}\n%%EOF\n",
        objects.len() + 1,
        info.unwrap_or_default()
    );
    out.into_bytes()
}

/// Whether poppler's tools are here; tests of what they do say so when not.
fn poppler() -> bool {
    let found = ["pdfinfo", "pdftoppm"]
        .iter()
        .all(|tool| std::process::Command::new(tool).arg("-v").output().is_ok());
    if !found {
        eprintln!("skipped: pdfinfo and pdftoppm are not installed");
    }
    found
}

fn kinds(content: &Value) -> Vec<&str> {
    content
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn read_file_returns_a_short_pdf_whole_as_a_document() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let bytes = pdf(10);
    std::fs::write(dir.path().join("ten.PDF"), &bytes).unwrap();

    let message = read_message(dir.path(), json!({ "path": "ten.PDF" })).await;

    let content = &message[0]["content"];
    assert_eq!(kinds(content), ["text", "document"]);
    let text = content[0]["text"].as_str().unwrap();
    assert!(text.starts_with("PDF file read: ten.PDF ("), "{text}");
    assert_eq!(
        content[1],
        json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": BASE64.encode(&bytes),
            },
        })
    );
}

#[tokio::test]
async fn read_file_asks_for_pages_of_a_longer_pdf() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("eleven.pdf"), pdf(11)).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "eleven.pdf" })).await;

    assert!(err, "{out}");
    assert_eq!(
        out,
        "This PDF has 11 pages, which is too many to read at once. Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Maximum 20 pages per request."
    );
}

#[tokio::test]
async fn read_file_renders_the_pages_asked_for_as_jpegs_at_100_dpi() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("long.pdf"), pdf(12)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "long.pdf", "pages": "2-3" })).await;

    let content = &message[0]["content"];
    assert_eq!(kinds(content), ["text", "image", "image"]);
    let text = content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("PDF pages extracted: 2 page(s) from long.pdf ("),
        "{text}"
    );
    let source = &content[1]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let page = image::load_from_memory(&decoded(source)).unwrap();
    assert_eq!((page.width(), page.height()), (278, 278));

    let message = read_message(dir.path(), json!({ "path": "long.pdf", "pages": "12" })).await;
    assert_eq!(kinds(&message[0]["content"]), ["text", "image"]);
}

#[tokio::test]
async fn read_file_cuts_a_page_range_at_the_last_page() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("three.pdf"), pdf(3)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "three.pdf", "pages": "2-5" })).await;
    assert_eq!(kinds(&message[0]["content"]), ["text", "image", "image"]);

    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "three.pdf", "pages": "5-6" }),
    )
    .await;
    assert!(err, "{out}");
    assert_eq!(
        out,
        "Requested pages 5-6 is outside the document (PDF has 3 pages). Use a range within 1-3, maximum 20 pages per request (e.g. pages: \"1-3\")."
    );
}

#[tokio::test]
async fn read_file_allows_twenty_pages_and_refuses_more() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("long.pdf"), pdf(21)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "long.pdf", "pages": "1-20" })).await;
    assert_eq!(message[0]["content"].as_array().unwrap().len(), 21);

    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "long.pdf", "pages": "1-21" }),
    )
    .await;
    assert!(err, "{out}");
    assert_eq!(
        out,
        "Page range \"1-21\" exceeds maximum of 20 pages per request. Please use a smaller range."
    );
}

#[tokio::test]
async fn read_file_refuses_pages_it_cannot_parse() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("three.pdf"), pdf(3)).unwrap();

    for pages in ["abc", "3-1", "0", "1,2", "1-", "-2", ""] {
        let (out, err) = call(
            dir.path(),
            "read_file",
            json!({ "path": "three.pdf", "pages": pages }),
        )
        .await;
        assert!(err, "{pages}: {out}");
        assert_eq!(
            out,
            format!(
                "Invalid pages parameter: \"{pages}\". Give one page (\"3\") or one range (\"1-5\"), not a list. To read several pages or ranges, read each one separately. Pages are 1-indexed."
            )
        );
    }
}

#[tokio::test]
async fn read_file_refuses_what_is_not_the_pdf_its_name_says() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "fake.pdf", "not a pdf\n");

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "fake.pdf" })).await;

    assert!(err, "{out}");
    assert_eq!(
        out,
        "File is not a valid PDF (missing %PDF- header): fake.pdf"
    );
}

#[tokio::test]
async fn read_file_refuses_a_pdf_too_large_to_send_whole_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut file = std::fs::File::create(dir.path().join("huge.pdf")).unwrap();
    std::io::Write::write_all(&mut file, b"%PDF-1.4\n").unwrap();
    file.set_len(90_000_001).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "huge.pdf" })).await;

    assert!(err, "{out}");
    assert!(out.contains("too large to send whole"), "{out}");
}

#[tokio::test]
async fn read_file_ignores_pages_on_a_text_file() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "hello\n");

    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "a.txt", "pages": "abc" }),
    )
    .await;

    assert_eq!((out.as_str(), err), ("     1\thello", false));
}

#[tokio::test]
async fn read_file_gives_a_pdfs_size_in_kilobytes_without_a_bare_decimal() {
    let dir = tempfile::tempdir().unwrap();
    for (bytes, shown) in [(1024, "(1KB)"), (3584, "(3.5KB)")] {
        let mut data = b"%PDF-1.4\n".to_vec();
        data.resize(bytes, b' ');
        std::fs::write(dir.path().join("sized.pdf"), data).unwrap();
        let message = read_message(dir.path(), json!({ "path": "sized.pdf" })).await;
        let text = message[0]["content"][0]["text"].as_str().unwrap();
        assert!(text.ends_with(shown), "{text}");
    }
}

fn picture_output(data: &str) -> Value {
    json!({ "output_type": "display_data", "metadata": {}, "data": { "image/png": data } })
}

fn notebook_of(outputs: Vec<Value>) -> Value {
    json!({
        "cells": [{ "cell_type": "code", "id": "c", "metadata": {}, "source": [], "outputs": outputs }],
        "metadata": {}, "nbformat": 4, "nbformat_minor": 5,
    })
}

#[tokio::test]
async fn read_file_counts_a_notebooks_images_among_its_outputs_size() {
    let dir = tempfile::tempdir().unwrap();
    let kept = BASE64.encode(png(30, 30, true));
    assert!(kept.len() < 10_000, "{}", kept.len());
    let large = BASE64.encode(png(100, 100, true));
    assert!(large.len() > 10_000, "{}", large.len());
    let small = BASE64.encode(png(1, 1, false));
    notebook(
        dir.path(),
        "kept.ipynb",
        &notebook_of(vec![picture_output(&kept)]),
    );
    notebook(
        dir.path(),
        "large.ipynb",
        &notebook_of(vec![picture_output(&large)]),
    );
    let many = vec![picture_output(&small); 10_000 / small.len() + 1];
    notebook(dir.path(), "many.ipynb", &notebook_of(many));

    let message = read_message(dir.path(), json!({ "path": "kept.ipynb" })).await;
    assert_eq!(message[0]["content"][1]["type"], "image");

    for name in ["large.ipynb", "many.ipynb"] {
        let message = read_message(dir.path(), json!({ "path": name })).await;
        let content = &message[0]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1, "{name}");
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .contains("too large to include"),
            "{name}: {content}"
        );
    }
}

#[tokio::test]
async fn read_file_counts_a_notebooks_images_toward_its_size() {
    let dir = tempfile::tempdir().unwrap();
    // Each cell's image is under the outputs' limit; together over 256 KB.
    let data = "A".repeat(9_000);
    let cells: Vec<Value> = (0..30)
        .map(|i| {
            json!({ "cell_type": "code", "id": format!("c{i}"), "metadata": {}, "source": [],
                    "outputs": [picture_output(&data)] })
        })
        .collect();
    notebook(
        dir.path(),
        "plots.ipynb",
        &json!({ "cells": cells, "metadata": {}, "nbformat": 4, "nbformat_minor": 5 }),
    );

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "plots.ipynb" })).await;

    assert!(err, "{out}");
    assert!(
        out.contains("exceeds maximum allowed size (256KB)"),
        "{out}"
    );
}

#[tokio::test]
async fn read_file_gives_the_scale_of_a_tall_narrow_image_by_its_long_edge() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tall.png"), png(1, 3000, false)).unwrap();

    let message = read_message(dir.path(), json!({ "path": "tall.png" })).await;

    assert_eq!(
        message[1]["text"],
        "[Image: original 1x3000, displayed at 1x2000. Multiply coordinates by 1.50 to map to original image.]"
    );
}

/// The CRC-32 of `bytes`, as a PNG chunk carries it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    let body = [&kind[..], data].concat();
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
    out
}

#[tokio::test]
async fn read_file_says_what_to_do_with_an_image_too_large_to_decode() {
    let dir = tempfile::tempdir().unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(&30_000u32.to_be_bytes());
    header.extend_from_slice(&30_000u32.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(png_chunk(b"IHDR", &header));
    bytes.extend(png_chunk(b"IDAT", &[]));
    bytes.extend(png_chunk(b"IEND", &[]));
    std::fs::write(dir.path().join("vast.png"), bytes).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "vast.png" })).await;

    assert!(err, "{out}");
    assert!(out.contains("resize it or export a smaller copy"), "{out}");
}

#[tokio::test]
async fn read_file_refuses_a_pipe_named_as_a_media_file_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["pipe.ipynb", "pipe.png", "pipe.pdf"] {
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join(name))
            .status()
            .unwrap();
        assert!(status.success());
        let (out, err) = call(dir.path(), "read_file", json!({ "path": name })).await;
        assert!(err, "{name}: {out}");
        assert!(out.contains("not a regular file"), "{name}: {out}");
    }
}

#[tokio::test]
async fn read_file_is_not_fooled_about_a_pdfs_pages_by_its_title() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let few = titled_pdf(12, Some("x\nPages:           1"));
    std::fs::write(dir.path().join("few.pdf"), few).unwrap();
    let many = titled_pdf(3, Some("x\nPages:           999"));
    std::fs::write(dir.path().join("many.pdf"), many).unwrap();

    let (out, err) = call(dir.path(), "read_file", json!({ "path": "few.pdf" })).await;
    assert!(err && out.contains("has 12 pages"), "{out}");

    let message = read_message(dir.path(), json!({ "path": "many.pdf" })).await;
    assert_eq!(kinds(&message[0]["content"]), ["text", "document"]);
}

#[tokio::test]
async fn read_file_keeps_a_failed_render_to_a_short_error() {
    if !poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut noisy = b"%PDF-1.4\n".to_vec();
    noisy.extend(std::iter::repeat_n(b"1 0 obj<<>>endobj garbage\n".as_slice(), 2_000).flatten());
    std::fs::write(dir.path().join("broken.pdf"), noisy).unwrap();

    let (out, err) = call(
        dir.path(),
        "read_file",
        json!({ "path": "broken.pdf", "pages": "1" }),
    )
    .await;

    assert!(err, "{out}");
    assert!(out.contains("corrupted or invalid"), "{out}");
    assert!(out.len() < 300, "{}", out.len());
}

#[tokio::test]
async fn read_file_gives_a_small_pdfs_size_in_bytes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tiny.pdf"), "%PDF-1.4\n").unwrap();

    let message = read_message(dir.path(), json!({ "path": "tiny.pdf" })).await;

    let text = message[0]["content"][0]["text"].as_str().unwrap();
    assert!(text.ends_with("(9B)"), "{text}");
}
